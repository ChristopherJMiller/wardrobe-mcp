use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use wardrobe_mcp::auth::{AllowList, Verifier};
use wardrobe_mcp::config::Config;
use wardrobe_mcp::extension;
use wardrobe_mcp::fingerprint::{Drift, ExtensionFiles, Fingerprint};
use wardrobe_mcp::firebase::{self, Endpoints, Session};
use wardrobe_mcp::images::ImageFetcher;
use wardrobe_mcp::ledger::Ledger;
use wardrobe_mcp::metrics::Metrics;
use wardrobe_mcp::overlay::Overlay;
use wardrobe_mcp::product::PageReader;
use wardrobe_mcp::saver::Saver;
use wardrobe_mcp::server::App;
use wardrobe_mcp::whering::Whering;
use wardrobe_mcp::USER_AGENT;

const USAGE: &str = "usage:
  wardrobe-mcp [serve]                       run the MCP server (configured by the environment)
  wardrobe-mcp link [--out FILE]             link a Whering account; writes its refresh token to FILE
                                             (default ./whering-refresh-token), mode 0600
  wardrobe-mcp fingerprint (--crx F | --dir D)
                                             print the extension's API fingerprint
  wardrobe-mcp extension-check --pin FILE (--crx F | --dir D)
                                             compare with FILE: exit 0 if the same, 3 if it differs only
                                             outside the calls this server makes, 1 if it changes them
  wardrobe-mcp unpack --crx F --out D        unpack an extension package, to read it as text";

#[tokio::main]
async fn main() -> ExitCode {
    use tracing_subscriber::util::SubscriberInitExt;
    wardrobe_mcp::log_subscriber(
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        std::io::stderr,
    )
    .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        None | Some("serve") => serve().await.map(|()| ExitCode::SUCCESS),
        Some("link") => link(&args[1..]).await,
        Some("fingerprint") => fingerprint(&args[1..]),
        Some("extension-check") => extension_check(&args[1..]),
        Some("unpack") => unpack(&args[1..]),
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        Some(other) => Err(anyhow::anyhow!("unknown command {other:?}\n{USAGE}")),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("wardrobe-mcp: {e:#}");
            ExitCode::from(2)
        }
    }
}

/// `--name value` from `args`.
fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn extension_files(args: &[String]) -> anyhow::Result<ExtensionFiles> {
    match (flag(args, "--crx"), flag(args, "--dir")) {
        (Some(crx), None) => {
            let bytes = std::fs::read(crx).map_err(|e| anyhow::anyhow!("{crx}: {e}"))?;
            ExtensionFiles::from_crx(&bytes).map_err(anyhow::Error::msg)
        }
        (None, Some(dir)) => ExtensionFiles::from_dir(Path::new(dir)).map_err(anyhow::Error::msg),
        _ => anyhow::bail!("give one of --crx FILE or --dir DIR\n{USAGE}"),
    }
}

fn fingerprint(args: &[String]) -> anyhow::Result<ExitCode> {
    let fp = Fingerprint::extract(&extension_files(args)?).map_err(anyhow::Error::msg)?;
    println!("{}", serde_json::to_string_pretty(&fp)?);
    Ok(ExitCode::SUCCESS)
}

fn unpack(args: &[String]) -> anyhow::Result<ExitCode> {
    let (Some(crx), Some(out)) = (flag(args, "--crx"), flag(args, "--out")) else {
        anyhow::bail!("give --crx FILE and --out DIR\n{USAGE}");
    };
    let bytes = std::fs::read(crx).map_err(|e| anyhow::anyhow!("{crx}: {e}"))?;
    let n = wardrobe_mcp::fingerprint::unpack_crx(&bytes, Path::new(out)).map_err(anyhow::Error::msg)?;
    println!("unpacked {n} files into {out}");
    Ok(ExitCode::SUCCESS)
}

fn extension_check(args: &[String]) -> anyhow::Result<ExitCode> {
    let pin_path = flag(args, "--pin").ok_or_else(|| anyhow::anyhow!("--pin FILE is required\n{USAGE}"))?;
    let pinned: Fingerprint =
        serde_json::from_str(&std::fs::read_to_string(pin_path).map_err(|e| anyhow::anyhow!("{pin_path}: {e}"))?)?;
    let live = Fingerprint::extract(&extension_files(args)?).map_err(anyhow::Error::msg)?;
    let print = |lines: &[String]| {
        for line in lines {
            println!("  {line}");
        }
    };
    match pinned.drift(&live, extension::IMPLEMENTED_METHODS) {
        Drift::None => {
            println!(
                "extension {}: its API client matches what wardrobe-mcp implements",
                live.version
            );
            Ok(ExitCode::SUCCESS)
        }
        Drift::Outside(all) => {
            println!(
                "extension {} differs from the pinned {} only outside the calls wardrobe-mcp makes; \
                 the pin can be regenerated as is:",
                live.version, pinned.version
            );
            print(&all);
            Ok(ExitCode::from(3))
        }
        Drift::Implemented { surface, all } => {
            println!(
                "extension {} changes calls wardrobe-mcp makes (pinned {}). Follow each change in the \
                 client and its tests before re-pinning:",
                live.version, pinned.version
            );
            print(&surface);
            if all.len() > surface.len() {
                println!("Everything that differs:");
                print(&all);
            }
            Ok(ExitCode::from(1))
        }
    }
}

async fn link(args: &[String]) -> anyhow::Result<ExitCode> {
    let out = PathBuf::from(flag(args, "--out").unwrap_or("whering-refresh-token"));
    eprintln!(
        "Link a Whering account the way the browser extension signs in:

  1. In a browser WITHOUT the Whering extension, open
       {}
  2. Sign in to Whering as you usually do.
  3. The page then tries to open a chrome-extension://…/index.html?authCode=… address, and the
     browser refuses it. Copy that address: Chrome shows it on its error page; Firefox prints it in
     the console (\"Prevented navigation to …\").
  4. Paste it here. The code works once, and only briefly.
",
        extension::login_url()
    );
    eprint!("authCode URL: ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let code = firebase::parse_auth_code(&line).map_err(anyhow::Error::msg)?;
    let linked = firebase::link(&Endpoints::default(), &code).await?;
    write_secret(&out, &linked.refresh_token)?;
    eprintln!(
        "Linked: the account greets you as {:?}. The refresh token is in {} (mode 0600).
Seal it into the cluster, then delete this file. Treat it like a password: it signs in as you.",
        linked.first_name.unwrap_or_default(),
        out.display()
    );
    Ok(ExitCode::SUCCESS)
}

fn write_secret(path: &Path, value: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    f.write_all(value.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

async fn serve() -> anyhow::Result<()> {
    let cfg = Config::from_env().map_err(|errs| anyhow::anyhow!("configuration: {}", errs.join("; ")))?;
    let emails = AllowList::load(cfg.allowed_emails_file.clone())?;
    let verifier = Arc::new(Verifier::new(&cfg.oidc_issuer, &cfg.expected_client_id, emails)?);
    let metrics = Arc::new(Metrics::default());
    let session = Arc::new(Session::new(Endpoints::default(), cfg.read_refresh_token()?));
    match session.token().await {
        Ok(_) => {
            metrics.link(true);
            tracing::info!("the Whering link works");
        }
        // Serve anyway: whering_status explains, and the metric can alert.
        Err(e) => {
            metrics.link(false);
            tracing::error!(error = %e, "the Whering link does not work");
        }
    }
    let saver = Saver::new(
        Whering::new(session, metrics.clone()),
        ImageFetcher::new(USER_AGENT),
        Ledger::open(&cfg.data_dir)?,
        cfg.limits.clone(),
        metrics,
    );
    let app = Arc::new(App {
        saver,
        pages: PageReader::new(USER_AGENT),
        overlay: Overlay::open(&cfg.data_dir)?,
        wardrobe: Default::default(),
        edits: Default::default(),
    });
    let cancel = CancellationToken::new();
    let router = wardrobe_mcp::http::router(app, verifier, &cfg.allowed_hosts, cfg.max_request_bytes, cancel.clone());
    let listener = tokio::net::TcpListener::bind(cfg.bind).await?;
    tracing::info!(addr = %cfg.bind, extension = extension::pinned_version(), "wardrobe-mcp listening");
    let shutdown = cancel.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            shutdown.cancel();
        })
        .await?;
    Ok(())
}
