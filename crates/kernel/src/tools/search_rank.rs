//! Okapi BM25 tool ranker ported from pi-codemode `ranking.ts`.

use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

const K1: f64 = 1.2;
const B: f64 = 0.75;
const NAME_WEIGHT: f64 = 3.0;
const NAMESPACE_WEIGHT: f64 = 0.5;

const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "is", "it", "of", "on",
    "or", "that", "the", "this", "to", "with",
];

/// A tool document for ranking: separate name, body text and namespace text.
pub struct SearchDocument {
    pub name: String,
    pub text: String,
    pub namespace_text: Option<String>,
}

struct IndexedDocument {
    name_terms: HashSet<String>,
    local_name_terms: Vec<String>,
    text_counts: HashMap<String, usize>,
    text_length: usize,
    namespace_terms: HashSet<String>,
}

struct Match {
    orig_index: usize,
    score: f64,
    covered: usize,
    exact: bool,
}

/// Rank document indices best-first (ties keep document order).
#[allow(clippy::cast_precision_loss)] // corpus sizes far below 2^53
pub fn rank_documents(query: &str, documents: &[SearchDocument], limit: usize) -> Vec<String> {
    let mut seen_query = HashSet::new();
    let query_terms: Vec<String> = tokenize(query)
        .into_iter()
        .filter(|t| seen_query.insert(t.clone()))
        .collect();
    if query_terms.is_empty() || documents.is_empty() || limit == 0 {
        return Vec::new();
    }
    let query_set: HashSet<&str> = query_terms.iter().map(String::as_str).collect();

    let indexed: Vec<IndexedDocument> = documents.iter().map(index_document).collect();
    let total_len: usize = indexed.iter().map(|d| d.text_length).sum();
    let mut average_length = total_len as f64 / indexed.len() as f64;
    if average_length == 0.0 {
        average_length = 1.0;
    }

    let n = indexed.len() as f64;
    let idf: Vec<f64> = query_terms
        .iter()
        .map(|term| {
            let freq = indexed
                .iter()
                .filter(|d| {
                    d.name_terms.contains(term)
                        || d.text_counts.contains_key(term)
                        || d.namespace_terms.contains(term)
                })
                .count() as f64;
            (1.0 + (n - freq + 0.5) / (freq + 0.5)).ln()
        })
        .collect();
    let full_name_bonus: f64 = idf.iter().sum();
    let exact_query = normalize_name(query);

    let mut matches: Vec<Match> = Vec::new();
    for (idx, doc) in indexed.iter().enumerate() {
        let norm = K1 * (1.0 - B + (B * doc.text_length as f64) / average_length);
        let mut score = 0.0;
        let mut covered = 0;
        for (t_idx, term) in query_terms.iter().enumerate() {
            let count = doc.text_counts.get(term).copied().unwrap_or(0) as f64;
            let weight = (if doc.name_terms.contains(term) {
                NAME_WEIGHT
            } else {
                0.0
            }) + (if doc.namespace_terms.contains(term) {
                NAMESPACE_WEIGHT
            } else {
                0.0
            }) + (count * (K1 + 1.0)) / (count + norm);
            if weight > 0.0 {
                covered += 1;
            }
            score += idf[t_idx] * weight;
        }
        if score == 0.0 {
            continue;
        }
        if !doc.local_name_terms.is_empty()
            && doc
                .local_name_terms
                .iter()
                .all(|t| query_set.contains(t.as_str()))
        {
            score += full_name_bonus;
        }
        let exact = !exact_query.is_empty()
            && (normalize_name(&documents[idx].name) == exact_query
                || normalize_name(&documents[idx].name).ends_with(&format!("__{exact_query}")));
        matches.push(Match {
            orig_index: idx,
            score,
            covered,
            exact,
        });
    }

    matches.sort_by(|a, b| {
        b.exact
            .cmp(&a.exact)
            .then(b.covered.cmp(&a.covered))
            .then(b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal))
            .then(a.orig_index.cmp(&b.orig_index))
    });
    matches
        .into_iter()
        .take(limit)
        .map(|m| documents[m.orig_index].name.clone())
        .collect()
}

fn index_document(document: &SearchDocument) -> IndexedDocument {
    let text_tokens = tokenize(&document.text);
    let mut text_counts: HashMap<String, usize> = HashMap::new();
    for term in &text_tokens {
        *text_counts.entry(term.clone()).or_insert(0) += 1;
    }
    let text_length = text_tokens.len();
    let last_segment = document.name.rsplit("__").next().unwrap_or(&document.name);
    let mut seen_local = HashSet::new();
    let local_name_terms: Vec<String> = tokenize(last_segment)
        .into_iter()
        .filter(|t| seen_local.insert(t.clone()))
        .collect();
    IndexedDocument {
        name_terms: tokenize(&document.name).into_iter().collect(),
        local_name_terms,
        text_counts,
        text_length,
        namespace_terms: document
            .namespace_text
            .as_deref()
            .map(tokenize)
            .unwrap_or_default()
            .into_iter()
            .collect(),
    }
}

fn is_han(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c)
        || ('\u{3400}'..='\u{4DBF}').contains(&c)
        || ('\u{F900}'..='\u{FAFF}').contains(&c)
}

/// Split camelCase and identifier separators into lowercase terms with stemming.
pub fn tokenize(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut pass1 = String::with_capacity(text.len());
    for (i, &c) in chars.iter().enumerate() {
        if i > 0
            && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit())
            && c.is_ascii_uppercase()
        {
            pass1.push(' ');
        }
        pass1.push(c);
    }
    let p1: Vec<char> = pass1.chars().collect();
    let mut pass2 = String::with_capacity(pass1.len());
    for (i, &c) in p1.iter().enumerate() {
        if i > 0
            && p1[i - 1].is_ascii_uppercase()
            && c.is_ascii_uppercase()
            && p1.get(i + 1).is_some_and(|n| n.is_ascii_lowercase())
        {
            pass2.push(' ');
        }
        pass2.push(c.to_ascii_lowercase());
    }
    let lowered: String = pass2.chars().flat_map(char::to_lowercase).collect();

    let mut tokens = Vec::new();
    for run in lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        push_run_tokens(run, &mut tokens);
    }
    tokens
        .into_iter()
        .filter(|t| !STOP_WORDS.contains(&t.as_str()))
        .map(|t| {
            if t.bytes().all(|b| b.is_ascii_alphanumeric()) {
                stem(&t)
            } else {
                t
            }
        })
        .filter(|t| !t.is_empty())
        .collect()
}

fn push_run_tokens(run: &str, out: &mut Vec<String>) {
    fn flush(buf: &mut String, is_han_buf: bool, out: &mut Vec<String>) {
        if buf.is_empty() {
            return;
        }
        if is_han_buf {
            let chars: Vec<char> = buf.chars().collect();
            if chars.len() == 1 {
                out.push(chars[0].to_string());
            } else {
                for pair in chars.windows(2) {
                    out.push(pair.iter().collect());
                }
            }
        } else {
            out.push(buf.clone());
        }
        buf.clear();
    }

    let mut buf = String::new();
    let mut buf_is_han: Option<bool> = None;
    for c in run.chars() {
        let h = is_han(c);
        if buf_is_han.is_some_and(|prev| prev != h) {
            flush(&mut buf, buf_is_han.unwrap_or(false), out);
        }
        buf_is_han = Some(h);
        buf.push(c);
    }
    if let Some(h) = buf_is_han {
        flush(&mut buf, h, out);
    }
}

fn stem(term: &str) -> String {
    if term.len() > 4 && term.ends_with("ies") {
        return format!("{}y", &term[..term.len() - 3]);
    }
    if term.len() > 4
        && ["ches", "shes", "sses", "xes", "zes"]
            .iter()
            .any(|s| term.ends_with(s))
    {
        return term[..term.len() - 2].to_string();
    }
    if term.len() > 3 && term.ends_with('s') && !term.ends_with("ss") {
        return term[..term.len() - 1].to_string();
    }
    term.to_string()
}

fn normalize_name(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Build searchable text from description and schema property names/descriptions.
pub fn tool_search_text(description: &str, schema: &Value) -> String {
    let mut parts = vec![description.to_string()];
    let mut seen = HashSet::new();
    schema_text(schema, schema, &mut parts, &mut seen, "#");
    parts
        .into_iter()
        .filter(|p| !p.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

const MAX_SCHEMA_DEPTH: usize = 64;

fn schema_text<'a>(
    schema: &'a Value,
    root: &'a Value,
    parts: &mut Vec<String>,
    seen: &mut HashSet<String>,
    ptr: &str,
) {
    schema_text_inner(schema, root, parts, seen, ptr, 0);
}

// Cap `$ref` chain depth so flat `$defs` chains cannot overflow worker stacks.
fn schema_text_inner<'a>(
    schema: &'a Value,
    root: &'a Value,
    parts: &mut Vec<String>,
    seen: &mut HashSet<String>,
    ptr: &str,
    depth: usize,
) {
    if depth >= MAX_SCHEMA_DEPTH {
        return;
    }
    if !seen.insert(ptr.to_string()) {
        return;
    }
    let Some(map) = schema.as_object() else {
        return;
    };
    if let Some(r) = map.get("$ref").and_then(Value::as_str) {
        if r.starts_with('#') {
            if let Some(target) = resolve_local_ref(root, r) {
                schema_text_inner(target, root, parts, seen, r, depth + 1);
            }
        }
    }
    if let Some(desc) = map.get("description").and_then(Value::as_str) {
        parts.push(desc.to_string());
    }
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        let mut keys: Vec<&String> = props.keys().collect();
        keys.sort();
        for name in keys {
            parts.push(name.clone());
            let child_ptr = format!("{ptr}/properties/{}", escape_pointer(name));
            if let Some(prop) = props.get(name.as_str()) {
                schema_text_inner(prop, root, parts, seen, &child_ptr, depth + 1);
            }
        }
    }
    if let Some(items) = map.get("items") {
        let child_ptr = format!("{ptr}/items");
        schema_text_inner(items, root, parts, seen, &child_ptr, depth + 1);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(arr) = map.get(key).and_then(Value::as_array) {
            for (i, item) in arr.iter().enumerate() {
                let child_ptr = format!("{ptr}/{key}/{i}");
                schema_text_inner(item, root, parts, seen, &child_ptr, depth + 1);
            }
        }
    }
}

fn escape_pointer(s: &str) -> String {
    s.replace('~', "~0").replace('/', "~1")
}

fn unescape_pointer(s: &str) -> String {
    s.replace("~1", "/").replace("~0", "~")
}

fn resolve_local_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for token in pointer.strip_prefix('/')?.split('/') {
        let key = unescape_pointer(token);
        cur = match cur {
            Value::Object(map) => map.get(&key)?,
            Value::Array(arr) => arr.get(key.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

#[cfg(test)]
#[path = "search_rank_test.rs"]
mod tests;
