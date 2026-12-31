//! The server's own notes on wardrobe pieces, and outfits made of them.
//!
//! Whering keeps its own classification of a piece (category, colours, tags) and offers this
//! server no way to edit it. What an assistant or a scheduled audit knows about a piece beyond that
//! (a name, its own category, brand and colours, materials, tags, attributes such as collar or
//! neckline, style tags, seasons, occasions, fit and styling notes) is kept here instead, with
//! the outfits put together from pieces. None of it is ever sent to Whering.
//!
//! One JSON document, `overlay.json`, rewritten whole on each change (to a temporary file, synced,
//! then renamed over the old one), so a crash leaves the old version or the new one, never half of
//! either. A damaged file stops startup rather than being replaced.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The most pieces with metadata, and the most outfits, the file keeps.
pub const MAX_PIECES: usize = 5000;
pub const MAX_OUTFITS: usize = 1000;
/// The most values in one list field (colours, seasons, occasions, style tags, materials).
pub const MAX_VALUES: usize = 20;
/// The most tags, and attributes, on one piece.
pub const MAX_TAGS: usize = 40;
pub const MAX_ATTRIBUTES: usize = 30;
/// The longest list value or attribute value, attribute key, name, category, brand or fit, and the
/// longest notes, in characters.
pub const MAX_VALUE_CHARS: usize = 50;
pub const MAX_KEY_CHARS: usize = 40;
pub const MAX_NAME_CHARS: usize = 100;
pub const MAX_NOTES_CHARS: usize = 2000;
/// The most pieces in one outfit.
pub const MAX_OUTFIT_PIECES: usize = 20;

/// Attribute keys to describe garments alike, so they can be filtered alike. Any other key may be
/// used too.
pub const SUGGESTED_ATTRIBUTES: &[&str] = &[
    "collar",
    "neckline",
    "sleeve_length",
    "length",
    "pattern",
    "closure",
    "pockets",
    "hem",
    "cuffs",
    "rise",
    "leg",
    "waist",
    "lining",
    "texture",
    "formality",
    "warmth",
    "layer",
];

/// A piece's metadata. List and attribute values are lower case, trimmed, with single spaces, each
/// once; attribute keys are lower case with `_` for spaces and dashes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brand: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub colours: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub materials: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub occasions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl Fields {
    pub fn is_empty(&self) -> bool {
        *self == Fields::default()
    }
}

/// A change to a piece's metadata as a caller gives it: a field left out is kept (or, with
/// `replace`, cleared); an empty list or string clears it. Attributes are changed key by key: a key
/// given an empty value is removed, keys left out are kept (or, with `replace`, dropped).
#[derive(Debug, Clone, Default)]
pub struct FieldsIn {
    pub name: Option<String>,
    pub category: Option<String>,
    pub brand: Option<String>,
    pub colours: Option<Vec<String>>,
    pub materials: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub attributes: Option<BTreeMap<String, String>>,
    pub style_tags: Option<Vec<String>>,
    pub seasons: Option<Vec<String>>,
    pub occasions: Option<Vec<String>>,
    pub fit: Option<String>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PieceRecord {
    #[serde(flatten)]
    pub fields: Fields,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outfit {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub piece_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub occasions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An outfit as a caller gives it.
#[derive(Debug, Clone, Default)]
pub struct OutfitIn {
    pub piece_ids: Vec<String>,
    pub name: Option<String>,
    pub occasions: Vec<String>,
    pub seasons: Vec<String>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Store {
    version: u32,
    #[serde(default)]
    pieces: BTreeMap<String, PieceRecord>,
    #[serde(default)]
    outfits: Vec<Outfit>,
}

impl Default for Store {
    fn default() -> Self {
        Store {
            version: 1,
            pieces: BTreeMap::new(),
            outfits: Vec::new(),
        }
    }
}

/// What `set` did to one piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetOutcome {
    Set,
    Unchanged,
    Cleared,
}

/// What `add_outfit` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutfitOutcome {
    Created,
    Exists,
    Updated,
}

pub struct Overlay {
    path: PathBuf,
    store: Mutex<Store>,
}

/// A Whering piece id: 1 to 64 of A-Z a-z 0-9 _ -.
pub fn valid_piece_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// An outfit's id: `o-` and 12 hex characters of the SHA-256 of its sorted piece ids, so the same
/// pieces always make the same outfit.
pub fn outfit_id(piece_ids: &[String]) -> String {
    let sorted: BTreeSet<&str> = piece_ids.iter().map(String::as_str).collect();
    let joined = sorted.into_iter().collect::<Vec<_>>().join(",");
    let h = hex::encode(Sha256::digest(joined.as_bytes()));
    format!("o-{}", &h[..12])
}

fn text(v: &str, field: &str, max: usize, lines: bool) -> Result<Option<String>, String> {
    let t = v.trim();
    if t.is_empty() {
        return Ok(None);
    }
    if t.chars().count() > max {
        return Err(format!("{field} is at most {max} characters"));
    }
    if t.chars()
        .any(|c| c.is_control() && !(lines && (c == '\n' || c == '\t')))
    {
        return Err(format!("{field} holds a control character"));
    }
    Ok(Some(t.to_string()))
}

/// One value: trimmed, lower case, single-spaced.
fn value(v: &str) -> String {
    v.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// A value as filters compare it: lower case, with dashes and underscores read as spaces, so
/// `round-neck`, `round_neck` and `Round neck` match.
pub fn canon(v: &str) -> String {
    v.to_lowercase()
        .replace(['-', '_'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// An attribute key: lower case, with `_` for spaces and dashes; 1 to 40 of a-z 0-9 _.
pub fn attribute_key(k: &str) -> Result<String, String> {
    let key = canon(k).replace(' ', "_");
    if key.is_empty() {
        return Err("an attribute key is empty".into());
    }
    if key.chars().count() > MAX_KEY_CHARS {
        return Err(format!("an attribute key is over {MAX_KEY_CHARS} characters"));
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(format!("attribute key {key:?} may hold only a-z, 0-9, spaces, - and _"));
    }
    Ok(key)
}

/// List values: trimmed, lower case, single-spaced, each once, in the order given, at most `max`.
pub fn values(v: &[String], field: &str, max: usize) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for (i, x) in v.iter().enumerate() {
        let x = value(x);
        if x.is_empty() {
            continue;
        }
        if x.chars().count() > MAX_VALUE_CHARS {
            return Err(format!("{field}[{i}] is over {MAX_VALUE_CHARS} characters"));
        }
        if x.chars().any(char::is_control) {
            return Err(format!("{field}[{i}] holds a control character"));
        }
        if !out.contains(&x) {
            out.push(x);
        }
    }
    if out.len() > max {
        return Err(format!("{field} holds at most {max} values"));
    }
    Ok(out)
}

/// `attributes` changed key by key, from `base`.
fn attributes(
    base: &BTreeMap<String, String>,
    change: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = base.clone();
    for (k, v) in change {
        let key = attribute_key(k)?;
        let v = value(v);
        if v.chars().count() > MAX_VALUE_CHARS {
            return Err(format!("attributes.{key} is over {MAX_VALUE_CHARS} characters"));
        }
        if v.chars().any(char::is_control) {
            return Err(format!("attributes.{key} holds a control character"));
        }
        if v.is_empty() {
            out.remove(&key);
        } else {
            out.insert(key, v);
        }
    }
    if out.len() > MAX_ATTRIBUTES {
        return Err(format!("a piece has at most {MAX_ATTRIBUTES} attributes"));
    }
    Ok(out)
}

/// The metadata `change` makes of `base`.
pub fn apply(base: Option<&Fields>, change: &FieldsIn, replace: bool) -> Result<Fields, String> {
    let empty = Fields::default();
    let base = if replace { &empty } else { base.unwrap_or(&empty) };
    let list = |given: &Option<Vec<String>>, old: &Vec<String>, field: &str, max: usize| match given {
        Some(v) => values(v, field, max),
        None => Ok(old.clone()),
    };
    let one = |given: &Option<String>, old: &Option<String>, field: &str, max: usize, lines: bool| match given {
        Some(v) => text(v, field, max, lines),
        None => Ok(old.clone()),
    };
    Ok(Fields {
        name: one(&change.name, &base.name, "name", MAX_NAME_CHARS, false)?,
        category: one(&change.category, &base.category, "category", MAX_NAME_CHARS, false)?.map(|c| value(&c)),
        brand: one(&change.brand, &base.brand, "brand", MAX_NAME_CHARS, false)?,
        colours: list(&change.colours, &base.colours, "colours", MAX_VALUES)?,
        materials: list(&change.materials, &base.materials, "materials", MAX_VALUES)?,
        tags: list(&change.tags, &base.tags, "tags", MAX_TAGS)?,
        attributes: match &change.attributes {
            Some(m) => attributes(&base.attributes, m)?,
            None => base.attributes.clone(),
        },
        style_tags: list(&change.style_tags, &base.style_tags, "style_tags", MAX_VALUES)?,
        seasons: list(&change.seasons, &base.seasons, "seasons", MAX_VALUES)?,
        occasions: list(&change.occasions, &base.occasions, "occasions", MAX_VALUES)?,
        fit: one(&change.fit, &base.fit, "fit", MAX_NAME_CHARS, false)?,
        notes: one(&change.notes, &base.notes, "notes", MAX_NOTES_CHARS, true)?,
    })
}

/// An outfit's fields, checked. Piece ids are checked for form here; whether they exist is the
/// caller's to check.
pub fn outfit_fields(o: &OutfitIn) -> Result<OutfitIn, String> {
    let mut ids: Vec<String> = Vec::new();
    for (i, id) in o.piece_ids.iter().enumerate() {
        let id = id.trim();
        if !valid_piece_id(id) {
            return Err(format!(
                "piece_ids[{i}] is not a piece id: 1 to 64 of A-Z a-z 0-9 _ - (list_wardrobe shows them)"
            ));
        }
        if !ids.iter().any(|x| x == id) {
            ids.push(id.to_string());
        }
    }
    if ids.is_empty() || ids.len() > MAX_OUTFIT_PIECES {
        return Err(format!("an outfit has 1 to {MAX_OUTFIT_PIECES} pieces"));
    }
    Ok(OutfitIn {
        piece_ids: ids,
        name: o
            .name
            .as_deref()
            .map(|n| text(n, "name", MAX_NAME_CHARS, false))
            .transpose()?
            .flatten(),
        occasions: values(&o.occasions, "occasions", MAX_VALUES)?,
        seasons: values(&o.seasons, "seasons", MAX_VALUES)?,
        notes: o
            .notes
            .as_deref()
            .map(|n| text(n, "notes", MAX_NOTES_CHARS, true))
            .transpose()?
            .flatten(),
    })
}

/// What Whering itself says about a piece, for filters to match as well as the metadata: every
/// value as [`canon`] makes it.
#[derive(Debug, Clone, Default)]
pub struct Native {
    /// Its taxonomy id (`tax`) and any category and subcategory.
    pub categories: Vec<String>,
    pub brand: Option<String>,
    /// Colour names and ids.
    pub colours: Vec<String>,
    /// Fabrics.
    pub materials: Vec<String>,
    /// Its attributes and styles, such as `round neck` or `minimal`.
    pub tags: Vec<String>,
    pub style_tags: Vec<String>,
    pub seasons: Vec<String>,
    pub occasions: Vec<String>,
}

/// Which pieces a `list_wardrobe` call asks for. List filters match any of their values, in this
/// server's metadata or in what Whering itself says; attribute, fit and text filters read the
/// metadata only. Every filter given must match.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// Text the category contains.
    pub category: Option<String>,
    /// Text the brand contains.
    pub brand: Option<String>,
    pub colours: Vec<String>,
    pub materials: Vec<String>,
    pub tags: Vec<String>,
    pub style_tags: Vec<String>,
    pub seasons: Vec<String>,
    pub occasions: Vec<String>,
    /// Attribute key to the value it must have, or `*` for any value.
    pub attributes: BTreeMap<String, String>,
    /// Attribute keys the piece must not have yet.
    pub missing_attributes: Vec<String>,
    /// Text the fit contains.
    pub fit: Option<String>,
    /// Text the metadata contains anywhere: name, category, brand, tags, attribute values, fit, notes.
    pub text: Option<String>,
    /// Only pieces with metadata (true) or without any (false).
    pub has_metadata: Option<bool>,
}

impl Filter {
    /// A filter from a caller's values: lists and texts made [`canon`], attribute keys checked.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        category: Option<&str>,
        brand: Option<&str>,
        lists: [&[String]; 6],
        attributes: &BTreeMap<String, String>,
        missing_attributes: &[String],
        fit: Option<&str>,
        text: Option<&str>,
        has_metadata: Option<bool>,
    ) -> Result<Filter, String> {
        let short = |v: Option<&str>, field: &str| -> Result<Option<String>, String> {
            match v.map(canon).filter(|s| !s.is_empty()) {
                Some(t) if t.chars().count() > MAX_NAME_CHARS => {
                    Err(format!("{field} is at most {MAX_NAME_CHARS} characters"))
                }
                t => Ok(t),
            }
        };
        let names = ["colours", "materials", "tags", "style_tags", "seasons", "occasions"];
        let mut l: Vec<Vec<String>> = Vec::new();
        for (v, name) in lists.iter().zip(names) {
            l.push(values(v, name, MAX_TAGS)?.iter().map(|x| canon(x)).collect());
        }
        let mut attrs = BTreeMap::new();
        for (k, v) in attributes {
            let v = v.trim();
            attrs.insert(
                attribute_key(k)?,
                if v == "*" || v.is_empty() { "*".into() } else { canon(v) },
            );
        }
        let missing = missing_attributes
            .iter()
            .map(|k| attribute_key(k))
            .collect::<Result<Vec<_>, _>>()?;
        let [colours, materials, tags, style_tags, seasons, occasions]: [Vec<String>; 6] =
            l.try_into().map_err(|_| "filters".to_string())?;
        Ok(Filter {
            category: short(category, "category")?,
            brand: short(brand, "brand")?,
            colours,
            materials,
            tags,
            style_tags,
            seasons,
            occasions,
            attributes: attrs,
            missing_attributes: missing,
            fit: short(fit, "fit")?,
            text: short(text, "metadata_text")?,
            has_metadata,
        })
    }

    pub fn is_active(&self) -> bool {
        self.category.is_some()
            || self.brand.is_some()
            || !(self.colours.is_empty()
                && self.materials.is_empty()
                && self.tags.is_empty()
                && self.style_tags.is_empty()
                && self.seasons.is_empty()
                && self.occasions.is_empty()
                && self.attributes.is_empty()
                && self.missing_attributes.is_empty())
            || self.fit.is_some()
            || self.text.is_some()
            || self.has_metadata.is_some()
    }

    /// Whether a piece with this metadata (or none), and what Whering says of it, matches.
    pub fn matches(&self, rec: Option<&Fields>, native: &Native) -> bool {
        if let Some(want) = self.has_metadata {
            if rec.is_some() != want {
                return false;
            }
        }
        let empty = Fields::default();
        let f = rec.unwrap_or(&empty);
        let any = |want: &[String], meta: &[String], native: &[String]| {
            want.is_empty()
                || want
                    .iter()
                    .any(|w| meta.iter().any(|m| canon(m) == *w) || native.contains(w))
        };
        let has = |hay: Option<&str>, needle: &str| hay.is_some_and(|h| canon(h).contains(needle));
        let in_category = |t: &str| has(f.category.as_deref(), t) || native.categories.iter().any(|c| c.contains(t));
        let in_brand = |t: &str| has(f.brand.as_deref(), t) || native.brand.as_deref().is_some_and(|b| b.contains(t));
        let in_metadata = |t: &str| {
            [&f.name, &f.category, &f.brand, &f.fit, &f.notes]
                .iter()
                .any(|v| has(v.as_deref(), t))
                || f.tags.iter().chain(f.attributes.values()).any(|v| canon(v).contains(t))
        };
        self.category.as_deref().is_none_or(in_category)
            && self.brand.as_deref().is_none_or(in_brand)
            && any(&self.colours, &f.colours, &native.colours)
            && any(&self.materials, &f.materials, &native.materials)
            && any(&self.tags, &f.tags, &native.tags)
            && any(&self.style_tags, &f.style_tags, &native.style_tags)
            && any(&self.seasons, &f.seasons, &native.seasons)
            && any(&self.occasions, &f.occasions, &native.occasions)
            && self
                .attributes
                .iter()
                .all(|(k, v)| f.attributes.get(k).is_some_and(|x| v == "*" || canon(x) == *v))
            && self.missing_attributes.iter().all(|k| !f.attributes.contains_key(k))
            && self.fit.as_deref().is_none_or(|t| has(f.fit.as_deref(), t))
            && self.text.as_deref().is_none_or(in_metadata)
    }
}

impl Overlay {
    /// Open (or start) `dir/overlay.json`. A damaged file stops startup rather than being replaced.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir).map_err(|e| anyhow::anyhow!("cannot create {}: {e}", dir.display()))?;
        let path = dir.join("overlay.json");
        let store = if path.exists() {
            let data = std::fs::read(&path).map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
            serde_json::from_slice(&data).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?
        } else {
            Store::default()
        };
        let o = Overlay {
            path,
            store: Mutex::new(store),
        };
        // Writable now, not at the first change.
        {
            let s = o.lock();
            o.persist(&s)?;
        }
        Ok(o)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn persist(&self, s: &Store) -> anyhow::Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(s)?;
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&data)?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.path)?;
            if let Some(dir) = self.path.parent() {
                std::fs::File::open(dir)?.sync_all()?;
            }
            Ok(())
        };
        write().map_err(|e| anyhow::anyhow!("cannot write {}: {e}", self.path.display()))
    }

    /// Change the store as `f` does, and keep the change only once it is on disk.
    fn change<T>(&self, f: impl FnOnce(&mut Store) -> Result<T, String>) -> anyhow::Result<Result<T, String>> {
        let mut s = self.lock();
        let mut next = s.clone();
        let out = match f(&mut next) {
            Ok(v) => v,
            Err(e) => return Ok(Err(e)),
        };
        if next != *s {
            self.persist(&next)?;
            *s = next;
        }
        Ok(Ok(out))
    }

    pub fn get(&self, piece_id: &str) -> Option<PieceRecord> {
        self.lock().pieces.get(piece_id).cloned()
    }

    /// Every piece's metadata.
    pub fn pieces(&self) -> BTreeMap<String, PieceRecord> {
        self.lock().pieces.clone()
    }

    /// Change the metadata of several pieces at once, each as [`apply`] does (left-out fields kept,
    /// or with `replace` cleared). Metadata with every field empty is removed. One result per
    /// change, in order: what happened and the metadata now, or why the change was refused (the
    /// others still apply).
    #[allow(clippy::type_complexity)]
    pub fn set(
        &self,
        changes: Vec<(String, FieldsIn)>,
        replace: bool,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Result<Vec<Result<(SetOutcome, Option<PieceRecord>), String>>, String>> {
        self.change(|s| {
            let mut out = Vec::new();
            for (id, change) in changes {
                let old = s.pieces.get(&id).cloned();
                let fields = match apply(old.as_ref().map(|r| &r.fields), &change, replace) {
                    Ok(f) => f,
                    Err(e) => {
                        out.push(Err(e));
                        continue;
                    }
                };
                let r = if fields.is_empty() {
                    if old.is_some() {
                        s.pieces.remove(&id);
                        (SetOutcome::Cleared, None)
                    } else {
                        (SetOutcome::Unchanged, None)
                    }
                } else if old.as_ref().map(|r| &r.fields) == Some(&fields) {
                    (SetOutcome::Unchanged, old)
                } else {
                    let rec = PieceRecord {
                        fields,
                        updated_at: now,
                    };
                    s.pieces.insert(id, rec.clone());
                    (SetOutcome::Set, Some(rec))
                };
                out.push(Ok(r));
            }
            if s.pieces.len() > MAX_PIECES {
                return Err(format!("metadata is kept for at most {MAX_PIECES} pieces"));
            }
            Ok(out)
        })
    }

    /// Every outfit, newest first.
    pub fn outfits(&self) -> Vec<Outfit> {
        let mut v = self.lock().outfits.clone();
        v.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.id.cmp(&b.id)));
        v
    }

    /// Add an outfit (already checked, [`outfit_fields`]). The same pieces make the same outfit:
    /// that one is answered, or with `replace` given this one's name, occasions, seasons and notes.
    pub fn add_outfit(
        &self,
        o: OutfitIn,
        replace: bool,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Result<(OutfitOutcome, Outfit), String>> {
        let id = outfit_id(&o.piece_ids);
        self.change(|s| {
            if let Some(old) = s.outfits.iter_mut().find(|x| x.id == id) {
                if !replace {
                    return Ok((OutfitOutcome::Exists, old.clone()));
                }
                let same = old.name == o.name
                    && old.occasions == o.occasions
                    && old.seasons == o.seasons
                    && old.notes == o.notes;
                if !same {
                    old.name = o.name;
                    old.occasions = o.occasions;
                    old.seasons = o.seasons;
                    old.notes = o.notes;
                    old.updated_at = now;
                }
                return Ok((
                    if same {
                        OutfitOutcome::Exists
                    } else {
                        OutfitOutcome::Updated
                    },
                    old.clone(),
                ));
            }
            if s.outfits.len() >= MAX_OUTFITS {
                return Err(format!("at most {MAX_OUTFITS} outfits are kept; delete some first"));
            }
            let outfit = Outfit {
                id: id.clone(),
                name: o.name,
                piece_ids: o.piece_ids,
                occasions: o.occasions,
                seasons: o.seasons,
                notes: o.notes,
                created_at: now,
                updated_at: now,
            };
            s.outfits.push(outfit.clone());
            Ok((OutfitOutcome::Created, outfit))
        })
    }

    /// Delete an outfit. Whether there was one.
    pub fn delete_outfit(&self, id: &str) -> anyhow::Result<bool> {
        let r = self.change(|s| {
            let before = s.outfits.len();
            s.outfits.retain(|o| o.id != id);
            Ok(s.outfits.len() != before)
        })?;
        Ok(r.unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn merge_keeps_what_is_left_out_and_replace_clears_it() {
        let base = apply(
            None,
            &FieldsIn {
                name: Some(" Cactuar tank ".into()),
                seasons: Some(s(&["Summer", "summer", "  Late   Spring "])),
                fit: Some("relaxed".into()),
                ..FieldsIn::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(base.name.as_deref(), Some("Cactuar tank"));
        assert_eq!(base.seasons, s(&["summer", "late spring"]));
        let merged = apply(
            Some(&base),
            &FieldsIn {
                occasions: Some(s(&["Gym"])),
                fit: Some(String::new()),
                ..FieldsIn::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(merged.name.as_deref(), Some("Cactuar tank"));
        assert_eq!(merged.occasions, s(&["gym"]));
        assert_eq!(merged.fit, None);
        let replaced = apply(
            Some(&base),
            &FieldsIn {
                occasions: Some(s(&["gym"])),
                ..FieldsIn::default()
            },
            true,
        )
        .unwrap();
        assert_eq!(
            replaced,
            Fields {
                occasions: s(&["gym"]),
                ..Fields::default()
            }
        );
    }

    #[test]
    fn values_are_bounded() {
        assert!(apply(
            None,
            &FieldsIn {
                seasons: Some(vec!["x".repeat(51)]),
                ..FieldsIn::default()
            },
            false
        )
        .unwrap_err()
        .contains("seasons[0]"));
        let many: Vec<String> = (0..21).map(|i| format!("t{i}")).collect();
        assert!(apply(
            None,
            &FieldsIn {
                style_tags: Some(many),
                ..FieldsIn::default()
            },
            false
        )
        .unwrap_err()
        .contains("at most 20"));
        assert!(apply(
            None,
            &FieldsIn {
                name: Some("a\u{7}b".into()),
                ..FieldsIn::default()
            },
            false
        )
        .is_err());
        let notes = apply(
            None,
            &FieldsIn {
                notes: Some("line one\nline two".into()),
                ..FieldsIn::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(notes.notes.as_deref(), Some("line one\nline two"));
    }

    #[test]
    fn survives_a_restart_and_reports_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let winter = FieldsIn {
            seasons: Some(s(&["Winter"])),
            ..FieldsIn::default()
        };
        let outcomes = |r: Vec<Result<(SetOutcome, Option<PieceRecord>), String>>| -> Vec<Result<SetOutcome, String>> {
            r.into_iter().map(|x| x.map(|(o, _)| o)).collect()
        };
        {
            let o = Overlay::open(dir.path()).unwrap();
            let bad = FieldsIn {
                name: Some("x".repeat(101)),
                ..FieldsIn::default()
            };
            let r = o
                .set(
                    vec![
                        ("p1".into(), winter.clone()),
                        ("p2".into(), FieldsIn::default()),
                        ("p3".into(), bad),
                    ],
                    false,
                    now,
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                outcomes(r),
                vec![
                    Ok(SetOutcome::Set),
                    Ok(SetOutcome::Unchanged),
                    Err("name is at most 100 characters".into())
                ]
            );
            let r = o.set(vec![("p1".into(), winter.clone())], false, now).unwrap().unwrap();
            assert_eq!(outcomes(r), vec![Ok(SetOutcome::Unchanged)]);
        }
        let o = Overlay::open(dir.path()).unwrap();
        assert_eq!(o.get("p1").unwrap().fields.seasons, s(&["winter"]));
        assert!(o.get("p2").is_none() && o.get("p3").is_none());
        // replace with nothing given clears it.
        let r = o
            .set(vec![("p1".into(), FieldsIn::default())], true, now)
            .unwrap()
            .unwrap();
        assert_eq!(outcomes(r), vec![Ok(SetOutcome::Cleared)]);
        assert!(o.pieces().is_empty());
        assert!(!dir.path().join("overlay.json.tmp").exists());
    }

    #[test]
    fn a_damaged_file_stops_startup() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("overlay.json"), "{not json").unwrap();
        assert!(Overlay::open(dir.path()).is_err());
    }

    #[test]
    fn outfits_by_their_pieces() {
        let dir = tempfile::tempdir().unwrap();
        let o = Overlay::open(dir.path()).unwrap();
        let now = Utc::now();
        let a = outfit_fields(&OutfitIn {
            piece_ids: s(&["p2", " p1", "p2"]),
            name: Some("Brunch".into()),
            occasions: s(&["Weekend"]),
            ..OutfitIn::default()
        })
        .unwrap();
        assert_eq!(a.piece_ids, s(&["p2", "p1"]));
        let (outcome, made) = o.add_outfit(a.clone(), false, now).unwrap().unwrap();
        assert_eq!(outcome, OutfitOutcome::Created);
        assert_eq!(made.id, outfit_id(&s(&["p1", "p2"])));
        // The same pieces in another order: the same outfit.
        let b = OutfitIn {
            piece_ids: s(&["p1", "p2"]),
            name: Some("Lunch".into()),
            ..OutfitIn::default()
        };
        let (outcome, same) = o.add_outfit(b.clone(), false, now).unwrap().unwrap();
        assert_eq!((outcome, same.name.as_deref()), (OutfitOutcome::Exists, Some("Brunch")));
        let (outcome, renamed) = o.add_outfit(b, true, now).unwrap().unwrap();
        assert_eq!(
            (outcome, renamed.name.as_deref()),
            (OutfitOutcome::Updated, Some("Lunch"))
        );
        assert_eq!(renamed.occasions, Vec::<String>::new());
        assert_eq!(o.outfits().len(), 1);
        assert!(outfit_fields(&OutfitIn {
            piece_ids: vec![],
            ..OutfitIn::default()
        })
        .is_err());
        assert!(outfit_fields(&OutfitIn {
            piece_ids: s(&["../x"]),
            ..OutfitIn::default()
        })
        .is_err());
        let o2 = Overlay::open(dir.path()).unwrap();
        assert_eq!(o2.outfits()[0].name.as_deref(), Some("Lunch"));
        assert!(o2.delete_outfit(&made.id).unwrap());
        assert!(!o2.delete_outfit(&made.id).unwrap());
        assert!(o2.outfits().is_empty());
    }

    #[test]
    fn filters() {
        let f = apply(
            None,
            &FieldsIn {
                name: Some("Cactuar tank".into()),
                category: Some("Tank Top".into()),
                tags: Some(s(&["Racerback", "graphic print"])),
                attributes: Some(BTreeMap::from([
                    ("Sleeve Length".to_string(), "Sleeveless".to_string()),
                    ("neckline".to_string(), "scoop".to_string()),
                ])),
                seasons: Some(s(&["summer"])),
                occasions: Some(s(&["gym", "weekend"])),
                fit: Some("Relaxed".into()),
                notes: Some("Pairs with the black shorts".into()),
                ..FieldsIn::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(
            f.attributes.get("sleeve_length").map(String::as_str),
            Some("sleeveless")
        );
        assert_eq!(f.category.as_deref(), Some("tank top"));
        let native = Native {
            categories: vec!["vest top".into()],
            tags: vec!["round neck".into(), "minimal".into()],
            colours: vec!["navy".into()],
            ..Native::default()
        };
        let none = Native::default();
        let filter = |category: Option<&str>,
                      lists: [&[String]; 6],
                      attrs: &[(&str, &str)],
                      missing: &[&str],
                      text: Option<&str>| {
            let attrs: BTreeMap<String, String> = attrs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            Filter::new(category, None, lists, &attrs, &s(missing), None, text, None).unwrap()
        };
        let e: &[String] = &[];
        // (with metadata and Whering's tags, with neither)
        let by = |flt: Filter| (flt.matches(Some(&f), &native), flt.matches(None, &none));
        assert_eq!(by(Filter::default()), (true, true));
        assert!(!Filter::default().is_active());
        let summer = s(&["Winter", "SUMMER"]);
        assert_eq!(
            by(filter(None, [e, e, e, e, &summer, e], &[], &[], None)),
            (true, false)
        );
        // A tag matches in the metadata or in Whering's own tags, dashes or not.
        let round = s(&["Round-Neck"]);
        assert_eq!(by(filter(None, [e, e, &round, e, e, e], &[], &[], None)), (true, false));
        let racer = s(&["racerback"]);
        assert_eq!(by(filter(None, [e, e, &racer, e, e, e], &[], &[], None)), (true, false));
        let navy = s(&["navy"]);
        assert_eq!(by(filter(None, [&navy, e, e, e, e, e], &[], &[], None)), (true, false));
        assert_eq!(by(filter(Some("vest"), [e; 6], &[], &[], None)), (true, false));
        assert_eq!(by(filter(Some("tank"), [e; 6], &[], &[], None)), (true, false));
        assert_eq!(
            by(filter(None, [e; 6], &[("sleeve-length", "sleeveless")], &[], None)),
            (true, false)
        );
        assert_eq!(by(filter(None, [e; 6], &[("neckline", "*")], &[], None)), (true, false));
        assert_eq!(by(filter(None, [e; 6], &[("collar", "*")], &[], None)), (false, false));
        // Pieces still to describe: no collar recorded, with metadata or without.
        assert_eq!(by(filter(None, [e; 6], &[], &["Collar"], None)), (true, true));
        assert_eq!(by(filter(None, [e; 6], &[], &["neckline"], None)), (false, true));
        assert_eq!(by(filter(None, [e; 6], &[], &[], Some("black shorts"))), (true, false));
        assert_eq!(by(filter(None, [e; 6], &[], &[], Some("graphic"))), (true, false));
        let work = s(&["work"]);
        assert_eq!(
            by(filter(None, [e, e, e, e, &summer, &work], &[], &[], None)),
            (false, false)
        );
        let only = |has| Filter {
            has_metadata: Some(has),
            ..Filter::default()
        };
        assert_eq!(by(only(false)), (false, true));
        assert_eq!(by(only(true)), (true, false));
        assert!(Filter::new(
            None,
            None,
            [e; 6],
            &BTreeMap::from([("bad!".to_string(), "x".to_string())]),
            &[],
            None,
            None,
            None
        )
        .is_err());
    }

    #[test]
    fn attributes_change_key_by_key() {
        let base = apply(
            None,
            &FieldsIn {
                attributes: Some(BTreeMap::from([
                    ("collar".to_string(), "Button-down".to_string()),
                    ("pattern".to_string(), "plaid".to_string()),
                ])),
                ..FieldsIn::default()
            },
            false,
        )
        .unwrap();
        let next = apply(
            Some(&base),
            &FieldsIn {
                attributes: Some(BTreeMap::from([
                    ("pattern".to_string(), String::new()),
                    ("Sleeve length".to_string(), "long".to_string()),
                ])),
                ..FieldsIn::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(
            next.attributes,
            BTreeMap::from([
                ("collar".to_string(), "button-down".to_string()),
                ("sleeve_length".to_string(), "long".to_string()),
            ])
        );
        let too_many: BTreeMap<String, String> = (0..31).map(|i| (format!("k{i}"), "v".to_string())).collect();
        assert!(apply(
            None,
            &FieldsIn {
                attributes: Some(too_many),
                ..FieldsIn::default()
            },
            false
        )
        .unwrap_err()
        .contains("at most 30"));
        assert!(attribute_key("x".repeat(41).as_str()).is_err());
        assert_eq!(attribute_key(" Sleeve - Length ").unwrap(), "sleeve_length");
        assert!(attribute_key("colour/main").is_err());
    }
}
