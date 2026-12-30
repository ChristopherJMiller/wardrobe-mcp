//! The drift check: a fingerprint of the extension's API client, read from its code without
//! running any of it.
//!
//! The fingerprint holds what a minifier leaves alone: string literals, object keys, method
//! names, and a few literal values (the API base, the Firebase config, the image `Accept`
//! header, the size rule, the list page size). A rebuild that only renames variables keeps the
//! same fingerprint; a change to an endpoint, a body field or a method does not.
//!
//! `extension/fingerprint.json` pins the fingerprint of the version this server implements.
//!
//! A difference is sorted into one of two kinds (see [`Fingerprint::drift`]). Either it
//! touches the *surface* this server implements: the literal values and the client methods in
//! [`IMPLEMENTED_METHODS`](crate::extension::IMPLEMENTED_METHODS), with their call sites. Or it
//! touches only the rest: the version, and methods the server does not mirror.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    /// `version` in manifest.json.
    pub version: String,
    /// The API client's base URL (`apiUrl`).
    pub api_base: String,
    /// `apiKey`, `authDomain` and `projectId` from the Firebase config.
    pub firebase: BTreeMap<String, String>,
    /// The API client class's methods, in order.
    pub client_methods: Vec<String>,
    /// Per method of the client class: the string and template literals (`${}` marks an
    /// expression) and the object keys written in it, parameters included. Two methods of one
    /// name (static and instance) share an entry; anything in the class body outside a method is
    /// under [`CLASS_BODY`].
    pub methods: BTreeMap<String, MethodPrint>,
    /// For each client method, the key sets of the object literals it is called with.
    pub call_sites: BTreeMap<String, BTreeSet<Vec<String>>>,
    /// The `Accept` header of the image fetch.
    pub image_accept: String,
    /// The content script's minimum image side, in pixels.
    pub min_image_side: u32,
    /// The `limit` the destination lists are fetched with.
    pub list_page_size: u32,
}

/// The key in [`Fingerprint::methods`] for what the class body holds outside its methods.
pub const CLASS_BODY: &str = "(class body)";

/// What one client method's code holds, besides its local names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MethodPrint {
    pub strings: BTreeSet<String>,
    pub keys: BTreeSet<String>,
    /// The same, from the module-level functions the method calls by bare name (`...$t(e)`):
    /// the JSON body and its `Content-Type` are set in one of those.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub helper_strings: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub helper_keys: BTreeSet<String>,
}

/// How a published extension differs from the pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drift {
    /// Identical.
    None,
    /// Only outside what this server implements, such as the version or an unmirrored
    /// method: the pin can be regenerated without changing the client.
    Outside(Vec<String>),
    /// In a call this server makes: the client has to follow, by hand.
    Implemented { surface: Vec<String>, all: Vec<String> },
}

/// The extension's files that matter: the manifest, the service worker and the content scripts.
#[derive(Debug, Clone)]
pub struct ExtensionFiles {
    pub manifest: String,
    pub background: String,
    pub content: String,
}

impl ExtensionFiles {
    /// From an unpacked extension directory.
    pub fn from_dir(dir: &Path) -> Result<Self, String> {
        let read =
            |rel: &str| std::fs::read_to_string(dir.join(rel)).map_err(|e| format!("{}: {e}", dir.join(rel).display()));
        Self::assemble(&read("manifest.json")?, |rel| read(rel))
    }

    /// From a Chrome Web Store package (CRX2 or CRX3).
    pub fn from_crx(bytes: &[u8]) -> Result<Self, String> {
        let zip = crx_zip(bytes)?;
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip)).map_err(|e| format!("crx zip: {e}"))?;
        let mut read = |rel: &str| -> Result<String, String> {
            let mut f = archive.by_name(rel).map_err(|e| format!("{rel} in the crx: {e}"))?;
            let mut s = String::new();
            f.read_to_string(&mut s).map_err(|e| format!("{rel}: {e}"))?;
            Ok(s)
        };
        let manifest = read("manifest.json")?;
        Self::assemble(&manifest, read)
    }

    fn assemble(manifest: &str, mut read: impl FnMut(&str) -> Result<String, String>) -> Result<Self, String> {
        let m: Json = serde_json::from_str(manifest).map_err(|e| format!("manifest.json: {e}"))?;
        let worker = m["background"]["service_worker"]
            .as_str()
            .ok_or("manifest.json names no background service worker")?;
        let background = read(worker)?;
        let mut content = String::new();
        for script in m["content_scripts"].as_array().into_iter().flatten() {
            for js in script["js"].as_array().into_iter().flatten() {
                if let Some(rel) = js.as_str() {
                    content.push_str(&read(rel)?);
                    content.push('\n');
                }
            }
        }
        Ok(ExtensionFiles {
            manifest: manifest.to_string(),
            background,
            content,
        })
    }
}

/// Unpacks a CRX (or plain zip) into `out`, for reading as text. Entries must stay inside `out`;
/// at most 5000 files and 100 MB in all. Returns how many files were written.
pub fn unpack_crx(bytes: &[u8], out: &Path) -> Result<usize, String> {
    const MAX_FILES: usize = 5000;
    const MAX_BYTES: u64 = 100 * 1024 * 1024;
    let zip = crx_zip(bytes)?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip)).map_err(|e| format!("crx zip: {e}"))?;
    if archive.len() > MAX_FILES {
        return Err(format!("{} entries; at most {MAX_FILES}", archive.len()));
    }
    let (mut files, mut total) = (0usize, 0u64);
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| format!("crx entry {i}: {e}"))?;
        let rel = entry
            .enclosed_name()
            .ok_or_else(|| format!("{:?} would land outside the output directory", entry.name()))?;
        let dest = out.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let mut data = Vec::new();
        (&mut entry)
            .take(MAX_BYTES + 1 - total)
            .read_to_end(&mut data)
            .map_err(|e| format!("{}: {e}", dest.display()))?;
        total += data.len() as u64;
        if total > MAX_BYTES {
            return Err(format!("more than {MAX_BYTES} bytes unpacked"));
        }
        std::fs::write(&dest, &data).map_err(|e| format!("{}: {e}", dest.display()))?;
        files += 1;
    }
    Ok(files)
}

/// The zip inside a CRX package.
fn crx_zip(bytes: &[u8]) -> Result<&[u8], String> {
    let u32_at = |i: usize| -> Result<usize, String> {
        bytes
            .get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
            .ok_or_else(|| "crx header is truncated".to_string())
    };
    if bytes.starts_with(b"PK\x03\x04") {
        return Ok(bytes);
    }
    if !bytes.starts_with(b"Cr24") {
        return Err("not a crx package (no Cr24 magic)".into());
    }
    let start = match u32_at(4)? {
        3 => 12 + u32_at(8)?,
        2 => 16 + u32_at(8)? + u32_at(12)?,
        v => return Err(format!("crx version {v} is not supported")),
    };
    bytes
        .get(start..)
        .ok_or_else(|| "crx header is longer than the file".into())
}

impl Fingerprint {
    pub fn extract(files: &ExtensionFiles) -> Result<Self, String> {
        let manifest: Json = serde_json::from_str(&files.manifest).map_err(|e| format!("manifest.json: {e}"))?;
        let version = manifest["version"]
            .as_str()
            .ok_or("manifest.json has no version")?
            .to_string();
        let bg = files.background.as_str();

        let api_base = capture(bg, r#"apiUrl\s*:\s*"([^"]+)""#, "the API base (apiUrl)")?;
        let mut firebase = BTreeMap::new();
        for key in ["apiKey", "authDomain", "projectId"] {
            let pattern = format!(r#"{key}\s*:\s*"([^"]+)"\s*,"#);
            firebase.insert(key.to_string(), capture(bg, &pattern, key)?);
        }
        let image_accept = capture(
            bg,
            r#"credentials\s*:\s*"include"\s*,[^}]{0,200}?Accept\s*:\s*"([^"]+)""#,
            "the image fetch's Accept header",
        )?;
        let min_image_side = capture(
            &files.content,
            r"offsetWidth\s*,\s*[A-Za-z_$][\w$]*\.offsetHeight\s*\)\s*>\s*(\d+)",
            "the content script's size rule",
        )?
        .parse()
        .map_err(|e| format!("size rule: {e}"))?;
        let list_page_size = capture(
            bg,
            r"page\s*:\s*0\s*,\s*limit\s*:\s*(\d+)\s*,\s*userId\s*:",
            "the list page size",
        )?
        .parse()
        .map_err(|e| format!("list page size: {e}"))?;

        let class = client_class(bg)?;
        let mut call_sites = BTreeMap::new();
        for m in &class.methods {
            if matches!(m.as_str(), "constructor" | "url" | "fetch") {
                continue;
            }
            let sites = call_site_keys(bg, m)?;
            if !sites.is_empty() {
                call_sites.insert(m.clone(), sites);
            }
        }
        Ok(Fingerprint {
            version,
            api_base,
            firebase,
            client_methods: class.methods,
            methods: class.prints,
            call_sites,
            image_accept,
            min_image_side,
            list_page_size,
        })
    }

    /// The differences from `self` (the pin) to `other`, one line per changed value, with its
    /// path (`methods.createPiece.strings: removed […], added […]`). Empty means identical.
    pub fn diff(&self, other: &Fingerprint) -> Vec<String> {
        let a = serde_json::to_value(self).unwrap_or_default();
        let b = serde_json::to_value(other).unwrap_or_default();
        let mut out = Vec::new();
        diff_json("", &a, &b, &mut out);
        out
    }

    /// The part this server implements: the literal values, the methods in `implemented`
    /// (absent ones stay absent, so a removed method shows), the class body, and their call
    /// sites. The version and every other method are left out.
    pub fn surface(&self, implemented: &[&str]) -> Fingerprint {
        let keep = |m: &str| m == CLASS_BODY || implemented.contains(&m);
        Fingerprint {
            version: String::new(),
            client_methods: self.client_methods.iter().filter(|m| keep(m)).cloned().collect(),
            methods: self
                .methods
                .iter()
                .filter(|(m, _)| keep(m))
                .map(|(m, p)| (m.clone(), p.clone()))
                .collect(),
            call_sites: self
                .call_sites
                .iter()
                .filter(|(m, _)| keep(m))
                .map(|(m, s)| (m.clone(), s.clone()))
                .collect(),
            ..self.clone()
        }
    }

    /// How `live` differs from this pin, sorted by whether it reaches `implemented`.
    pub fn drift(&self, live: &Fingerprint, implemented: &[&str]) -> Drift {
        let all = self.diff(live);
        if all.is_empty() {
            return Drift::None;
        }
        let surface = self.surface(implemented).diff(&live.surface(implemented));
        if surface.is_empty() {
            Drift::Outside(all)
        } else {
            Drift::Implemented { surface, all }
        }
    }
}

fn diff_json(path: &str, a: &Json, b: &Json, out: &mut Vec<String>) {
    if a == b {
        return;
    }
    let at = |k: &str| {
        if path.is_empty() {
            k.to_string()
        } else {
            format!("{path}.{k}")
        }
    };
    match (a, b) {
        (Json::Object(x), Json::Object(y)) => {
            let keys: BTreeSet<&String> = x.keys().chain(y.keys()).collect();
            for k in keys {
                match (x.get(k), y.get(k)) {
                    (Some(xv), Some(yv)) => diff_json(&at(k), xv, yv, out),
                    (Some(xv), None) => out.push(format!("{}: removed (was {})", at(k), clip(xv))),
                    (None, Some(yv)) => out.push(format!("{}: added {}", at(k), clip(yv))),
                    (None, None) => {}
                }
            }
        }
        (Json::Array(x), Json::Array(y)) => {
            let gone: Vec<&Json> = x.iter().filter(|v| !y.contains(v)).collect();
            let new: Vec<&Json> = y.iter().filter(|v| !x.contains(v)).collect();
            if gone.is_empty() && new.is_empty() {
                out.push(format!("{path}: same items, different order or count"));
            } else {
                out.push(format!("{path}: removed {}, added {}", compact(&gone), compact(&new)));
            }
        }
        _ => out.push(format!("{path}: was {a}, now {b}")),
    }
}

/// A value for a diff line, cut short when long.
fn clip(v: &Json) -> String {
    let s = v.to_string();
    if s.chars().count() > 300 {
        format!("{}…", s.chars().take(300).collect::<String>())
    } else {
        s
    }
}

fn compact(v: &[&Json]) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

fn capture(src: &str, pattern: &str, what: &str) -> Result<String, String> {
    let re = Regex::new(pattern).map_err(|e| format!("{what}: bad pattern: {e}"))?;
    re.captures(src)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| format!("could not find {what}"))
}

struct ClassInfo {
    methods: Vec<String>,
    prints: BTreeMap<String, MethodPrint>,
}

/// The API client: the class whose body holds the `"auth/exchange-auth-code"` literal.
fn client_class(src: &str) -> Result<ClassInfo, String> {
    let anchor = src
        .find("\"auth/exchange-auth-code\"")
        .ok_or("could not find the API client (no \"auth/exchange-auth-code\" literal)")?;
    let class_re = Regex::new(r"class\s+[A-Za-z_$][\w$]*(\s+extends\s+[^{]+)?\{").expect("static pattern");
    let start = class_re
        .find_iter(&src[..anchor])
        .last()
        .map(|m| m.start())
        .ok_or("could not find the class around the API client")?;
    let mut lx = Lexer::new(src, start);
    // Up to the class body's opening brace.
    loop {
        match lx.next_tok()? {
            Some(Tok::Punct(p)) if p == "{" => break,
            Some(_) => {}
            None => return Err("the client class has no body".into()),
        }
    }
    let mut info = ClassInfo {
        methods: Vec::new(),
        prints: BTreeMap::new(),
    };
    let (mut depth, mut parens) = (1usize, 0usize);
    // The method being read: set at its name, back to the class body when its block closes.
    let mut current = CLASS_BODY.to_string();
    // Per method, the names it calls bare.
    let mut called: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // The last three tokens, newest last.
    let mut window: Vec<Tok> = Vec::new();
    while let Some(t) = lx.next_tok()? {
        match &t {
            Tok::Str(s) | Tok::Tmpl(s) => {
                info.prints
                    .entry(current.clone())
                    .or_default()
                    .strings
                    .insert(s.clone());
            }
            Tok::Punct(p) if p == "(" => {
                if depth == 1 && parens == 0 {
                    if let Some(Tok::Ident(name)) = window.last() {
                        if !matches!(name.as_str(), "static" | "async" | "get" | "set") {
                            info.methods.push(name.clone());
                            current = name.clone();
                            info.prints.entry(current.clone()).or_default();
                        }
                    }
                } else if current != CLASS_BODY {
                    // A call by bare name (`$t(e)`, not `this.fetch(` or `new URL(`): maybe a helper.
                    if let [.., before, Tok::Ident(name)] = window.as_slice() {
                        let bare = !matches!(before, Tok::Punct(b) if b == ".")
                            && !matches!(before, Tok::Ident(b) if b == "new" || b == "function");
                        if bare && !is_keyword(name) {
                            called.entry(current.clone()).or_default().insert(name.clone());
                        }
                    }
                }
                parens += 1;
            }
            Tok::Punct(p) if p == ")" => parens = parens.saturating_sub(1),
            Tok::Punct(p) if p == "{" => depth += 1,
            Tok::Punct(p) if p == "}" => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                if depth == 1 && parens == 0 {
                    current = CLASS_BODY.to_string();
                }
            }
            Tok::Punct(p) if p == ":" => {
                if let [.., before, key] = window.as_slice() {
                    let opens = matches!(before, Tok::Punct(b) if b == "{" || b == ",");
                    if opens {
                        if let Tok::Ident(k) | Tok::Str(k) = key {
                            info.prints.entry(current.clone()).or_default().keys.insert(k.clone());
                        }
                    }
                }
            }
            _ => {}
        }
        window.push(t);
        if window.len() > 3 {
            window.remove(0);
        }
    }
    if depth != 0 {
        return Err("the client class does not end".into());
    }
    if info.methods.is_empty() {
        return Err("the client class has no methods".into());
    }
    for (method, names) in called {
        let print = info.prints.entry(method).or_default();
        for name in names {
            if let Some(helper) = function_print(src, &name)? {
                print.helper_strings.extend(helper.strings);
                print.helper_keys.extend(helper.keys);
            }
        }
    }
    Ok(info)
}

fn is_keyword(w: &str) -> bool {
    matches!(
        w,
        "if" | "for"
            | "while"
            | "switch"
            | "catch"
            | "return"
            | "typeof"
            | "await"
            | "yield"
            | "void"
            | "delete"
            | "in"
            | "of"
            | "instanceof"
            | "do"
            | "else"
            | "throw"
            | "case"
            | "super"
            | "import"
    )
}

/// The strings and keys of every `function NAME(…){…}` declaration in `src`, merged; `None` when
/// there is none (a global such as `fetch`, or a local arrow function). Minifiers reuse short
/// names in nested scopes, so this may take in more than the helper; that errs towards drift.
fn function_print(src: &str, name: &str) -> Result<Option<MethodPrint>, String> {
    let re =
        Regex::new(&format!(r"(?:^|[^\w$.])function\s+{}\s*\(", regex::escape(name))).map_err(|e| e.to_string())?;
    let mut found: Option<MethodPrint> = None;
    for m in re.find_iter(src) {
        let at = m.start() + m.as_str().find("function").unwrap_or(0);
        let mut lx = Lexer::new(src, at);
        let print = found.get_or_insert_with(MethodPrint::default);
        let (mut depth, mut parens, mut started) = (0usize, 0usize, false);
        let mut window: Vec<Tok> = Vec::new();
        let mut budget = 200_000usize;
        while let Some(t) = lx.next_tok()? {
            budget = budget
                .checked_sub(1)
                .ok_or_else(|| format!("function {name} does not end"))?;
            match &t {
                Tok::Str(s) | Tok::Tmpl(s) => {
                    print.strings.insert(s.clone());
                }
                Tok::Punct(p) if p == "(" => parens += 1,
                Tok::Punct(p) if p == ")" => parens = parens.saturating_sub(1),
                Tok::Punct(p) if p == "{" => {
                    if !started && parens == 0 {
                        started = true;
                    }
                    depth += 1;
                }
                Tok::Punct(p) if p == "}" => {
                    depth = depth.saturating_sub(1);
                    if started && depth == 0 {
                        break;
                    }
                }
                Tok::Punct(p) if p == ":" => {
                    if let [.., before, key] = window.as_slice() {
                        if matches!(before, Tok::Punct(b) if b == "{" || b == ",") {
                            if let Tok::Ident(k) | Tok::Str(k) = key {
                                print.keys.insert(k.clone());
                            }
                        }
                    }
                }
                _ => {}
            }
            window.push(t);
            if window.len() > 3 {
                window.remove(0);
            }
        }
    }
    Ok(found)
}

/// The key sets of the object literals passed to `.method(`, one set per object argument
/// (`f(id, {a, b})` gives `["a", "b"]`). Arguments that are not object literals are not seen.
fn call_site_keys(src: &str, method: &str) -> Result<BTreeSet<Vec<String>>, String> {
    let mut out = BTreeSet::new();
    let needle = format!(".{method}(");
    for (at, _) in src.match_indices(&needle) {
        let mut lx = Lexer::new(src, at + needle.len() - 1);
        lx.next_tok()?; // (
                        // Depths inside the call: parentheses (the call's own is 1), braces, brackets.
        let (mut parens, mut depth, mut brackets) = (1usize, 0usize, 0usize);
        let mut keys: Option<BTreeSet<String>> = None;
        let mut prev: Option<Tok> = None;
        let mut pending: Option<String> = None;
        while let Some(t) = lx.next_tok()? {
            let top = parens == 1 && depth == 1 && brackets == 0;
            // A shorthand key (`{a,b}`) shows only when the comma or brace after it arrives.
            if let (Some(k), Some(set)) = (pending.take(), keys.as_mut()) {
                if matches!(&t, Tok::Punct(p) if p == ":" || p == "," || p == "}") {
                    set.insert(k);
                }
            }
            match &t {
                Tok::Punct(p) if p == "{" => {
                    if parens == 1 && depth == 0 && brackets == 0 {
                        keys = Some(BTreeSet::new());
                    }
                    depth += 1;
                }
                Tok::Punct(p) if p == "}" => {
                    depth = depth.saturating_sub(1);
                    if parens == 1 && depth == 0 && brackets == 0 {
                        if let Some(set) = keys.take() {
                            out.insert(set.into_iter().collect());
                        }
                    }
                }
                Tok::Punct(p) if p == "(" => parens += 1,
                Tok::Punct(p) if p == ")" => {
                    parens -= 1;
                    if parens == 0 {
                        break;
                    }
                }
                Tok::Punct(p) if p == "[" => brackets += 1,
                Tok::Punct(p) if p == "]" => brackets = brackets.saturating_sub(1),
                Tok::Punct(p) if p == "..." && top => {
                    if let Some(set) = keys.as_mut() {
                        set.insert("...".into());
                    }
                }
                Tok::Ident(k) | Tok::Str(k) if top => {
                    if matches!(&prev, Some(Tok::Punct(p)) if p == "{" || p == ",") {
                        pending = Some(k.clone());
                    }
                }
                _ => {}
            }
            prev = Some(t);
        }
    }
    Ok(out)
}

/// A JavaScript token, as much as the fingerprint needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tok {
    Ident(String),
    /// A quoted string's raw contents.
    Str(String),
    /// A template literal's text, with `${}` for each expression.
    Tmpl(String),
    Num,
    Regex,
    Punct(String),
}

/// A forgiving JavaScript tokenizer, started at a known token boundary.
pub struct Lexer<'a> {
    s: &'a [u8],
    pos: usize,
    regex_ok: bool,
}

const REGEX_AFTER_WORDS: &[&str] = &[
    "return",
    "typeof",
    "case",
    "do",
    "else",
    "in",
    "of",
    "new",
    "delete",
    "void",
    "throw",
    "instanceof",
    "yield",
    "await",
];

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str, pos: usize) -> Self {
        Lexer {
            s: src.as_bytes(),
            pos,
            regex_ok: true,
        }
    }

    fn at(&self, k: usize) -> Option<u8> {
        self.s.get(self.pos + k).copied()
    }

    fn text(&self, from: usize, to: usize) -> String {
        String::from_utf8_lossy(&self.s[from..to]).into_owned()
    }

    fn skip_space_and_comments(&mut self) -> Result<(), String> {
        loop {
            match (self.at(0), self.at(1)) {
                (Some(c), _) if c.is_ascii_whitespace() => self.pos += 1,
                (Some(b'/'), Some(b'/')) => {
                    while let Some(c) = self.at(0) {
                        if c == b'\n' {
                            break;
                        }
                        self.pos += 1;
                    }
                }
                (Some(b'/'), Some(b'*')) => {
                    let rest = &self.s[self.pos + 2..];
                    let end = rest.windows(2).position(|w| w == b"*/").ok_or("unterminated comment")?;
                    self.pos += 2 + end + 2;
                }
                _ => return Ok(()),
            }
        }
    }

    pub fn next_tok(&mut self) -> Result<Option<Tok>, String> {
        self.skip_space_and_comments()?;
        let Some(c) = self.at(0) else { return Ok(None) };
        let tok = match c {
            b'"' | b'\'' => {
                let s = self.string(c)?;
                self.regex_ok = false;
                Tok::Str(s)
            }
            b'`' => {
                let s = self.template()?;
                self.regex_ok = false;
                Tok::Tmpl(s)
            }
            b'0'..=b'9' => {
                self.number();
                Tok::Num
            }
            b'.' if self.at(1).is_some_and(|d| d.is_ascii_digit()) => {
                self.number();
                Tok::Num
            }
            b'.' if self.at(1) == Some(b'.') && self.at(2) == Some(b'.') => {
                self.pos += 3;
                self.regex_ok = true;
                Tok::Punct("...".into())
            }
            c if c == b'_' || c == b'$' || c == b'#' || c.is_ascii_alphabetic() || c >= 0x80 => {
                let start = self.pos;
                self.pos += 1;
                while let Some(d) = self.at(0) {
                    if d == b'_' || d == b'$' || d.is_ascii_alphanumeric() || d >= 0x80 {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                let word = self.text(start, self.pos);
                self.regex_ok = REGEX_AFTER_WORDS.contains(&word.as_str());
                Tok::Ident(word)
            }
            b'/' if self.regex_ok => {
                self.regex()?;
                self.regex_ok = false;
                Tok::Regex
            }
            _ => {
                self.pos += 1;
                self.regex_ok = !matches!(c, b')' | b']');
                Tok::Punct((c as char).to_string())
            }
        };
        Ok(Some(tok))
    }

    fn number(&mut self) {
        while let Some(d) = self.at(0) {
            if d.is_ascii_alphanumeric() || d == b'.' || d == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        self.regex_ok = false;
    }

    fn string(&mut self, quote: u8) -> Result<String, String> {
        let start = self.pos + 1;
        self.pos += 1;
        loop {
            match self.at(0) {
                None | Some(b'\n') => return Err("unterminated string".into()),
                Some(b'\\') => self.pos += 2,
                Some(c) if c == quote => {
                    let s = self.text(start, self.pos);
                    self.pos += 1;
                    return Ok(s);
                }
                Some(_) => self.pos += 1,
            }
        }
    }

    fn template(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            match self.at(0) {
                None => return Err("unterminated template literal".into()),
                Some(b'\\') => {
                    out.extend_from_slice(&self.s[self.pos..(self.pos + 2).min(self.s.len())]);
                    self.pos += 2;
                }
                Some(b'`') => {
                    self.pos += 1;
                    return Ok(String::from_utf8_lossy(&out).into_owned());
                }
                Some(b'$') if self.at(1) == Some(b'{') => {
                    self.pos += 2;
                    out.extend_from_slice(b"${}");
                    self.skip_expression()?;
                }
                Some(c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    /// Skip a template expression up to and including its closing brace.
    fn skip_expression(&mut self) -> Result<(), String> {
        self.regex_ok = true;
        let mut depth = 0usize;
        loop {
            match self.next_tok()? {
                None => return Err("unterminated template expression".into()),
                Some(Tok::Punct(p)) if p == "{" => depth += 1,
                Some(Tok::Punct(p)) if p == "}" => {
                    if depth == 0 {
                        return Ok(());
                    }
                    depth -= 1;
                }
                Some(_) => {}
            }
        }
    }

    fn regex(&mut self) -> Result<(), String> {
        self.pos += 1;
        let mut in_class = false;
        loop {
            match self.at(0) {
                None | Some(b'\n') => return Err("unterminated regular expression".into()),
                Some(b'\\') => self.pos += 2,
                Some(b'[') => {
                    in_class = true;
                    self.pos += 1;
                }
                Some(b']') => {
                    in_class = false;
                    self.pos += 1;
                }
                Some(b'/') if !in_class => {
                    self.pos += 1;
                    while self.at(0).is_some_and(|f| f.is_ascii_alphabetic()) {
                        self.pos += 1;
                    }
                    return Ok(());
                }
                Some(_) => self.pos += 1,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(src: &str) -> Vec<Tok> {
        let mut lx = Lexer::new(src, 0);
        let mut out = Vec::new();
        while let Some(t) = lx.next_tok().unwrap() {
            out.push(t);
        }
        out
    }

    #[test]
    fn templates_regexes_and_comments() {
        let t = toks(r#"a=`users/${e.id}/x${`in${1}`}`/2;/*hidden*/b=/[/}]+/g.test(c)//gone"#);
        assert!(t.contains(&Tok::Tmpl("users/${}/x${}".into())), "{t:?}");
        assert!(t.contains(&Tok::Regex), "{t:?}");
        // `/2` after a template is division, not a regular expression.
        assert_eq!(t.iter().filter(|x| **x == Tok::Regex).count(), 1);
        assert!(!t
            .iter()
            .any(|x| matches!(x, Tok::Ident(w) if w == "hidden" || w == "gone")));
    }

    #[test]
    fn crx_headers() {
        let zip = b"PK\x03\x04rest".to_vec();
        let mut v3 = b"Cr24".to_vec();
        v3.extend(3u32.to_le_bytes());
        v3.extend(4u32.to_le_bytes());
        v3.extend(b"HDR!");
        v3.extend(&zip);
        assert_eq!(crx_zip(&v3).unwrap(), &zip[..]);
        let mut v2 = b"Cr24".to_vec();
        v2.extend(2u32.to_le_bytes());
        v2.extend(2u32.to_le_bytes());
        v2.extend(1u32.to_le_bytes());
        v2.extend(b"KKS");
        v2.extend(&zip);
        assert_eq!(crx_zip(&v2).unwrap(), &zip[..]);
        assert!(crx_zip(b"nope").is_err());
    }

    #[test]
    fn unpacks_inside_the_directory_only() {
        use std::io::Write;
        let zip_of = |entries: &[(&str, &[u8])]| {
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            for (name, data) in entries {
                w.start_file(*name, opts).unwrap();
                w.write_all(data).unwrap();
            }
            w.finish().unwrap().into_inner()
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("ext");
        let mut crx = b"Cr24".to_vec();
        crx.extend(3u32.to_le_bytes());
        crx.extend(0u32.to_le_bytes());
        crx.extend(zip_of(&[("manifest.json", b"{}"), ("js/a.js", b"x")]));
        assert_eq!(unpack_crx(&crx, &out).unwrap(), 2);
        assert_eq!(std::fs::read(out.join("js/a.js")).unwrap(), b"x");
        let evil = zip_of(&[("../evil.js", b"x")]);
        assert!(unpack_crx(&evil, &out).unwrap_err().contains("outside"));
        assert!(!dir.path().join("evil.js").exists());
    }
}
