//! Fast in-memory and path-indexed search over [`crate::types::DiskTree`].

use crate::types::{DiskTree, FileEntry, FilterOptions, SearchHit, SearchQuery};
use regex::{Regex, RegexBuilder};
use std::cmp::Ordering;
use std::path::Path;

/// Ordering strategy applied to search results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchSortMode {
    /// Rank by match relevance (with a bounded recency bonus and recency tie-breaking).
    #[default]
    Relevance,
    /// Sort newest modified entries first, breaking ties by relevance score.
    ModifiedDesc,
    /// Sort largest entries first, breaking ties by relevance score.
    SizeDesc,
    /// Sort alphabetically by entry name (case-insensitive), then path.
    NameAsc,
}

/// Inclusive or exclusive byte-size bound parsed from a query token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SizeBound {
    value: u64,
    exclusive: bool,
}

impl SizeBound {
    #[inline]
    fn satisfies_min(self, size_bytes: u64) -> bool {
        if self.exclusive {
            size_bytes > self.value
        } else {
            size_bytes >= self.value
        }
    }

    #[inline]
    fn satisfies_max(self, size_bytes: u64) -> bool {
        if self.exclusive {
            size_bytes < self.value
        } else {
            size_bytes <= self.value
        }
    }
}

/// Structured representation extracted from [`SearchQuery::text`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ParsedQuery {
    /// Free-text search tokens (already lowercased).
    tokens: Vec<String>,
    /// Lowercased extensions without leading dots (e.g. `"rs"`, `"png"`).
    extensions: Vec<String>,
    /// Inline lower size constraints (e.g. `>10MB`, `>=1KB`).
    min_bounds: Vec<SizeBound>,
    /// Inline upper size constraints (e.g. `<1KB`, `<=500B`).
    max_bounds: Vec<SizeBound>,
    /// Optional inline sort directive (e.g. `sort:recent`).
    sort_mode: Option<SearchSortMode>,
}

impl ParsedQuery {
    fn parse(raw: &str) -> Self {
        let mut parsed = Self::default();

        for token in split_query_tokens(raw) {
            if token.is_empty() {
                continue;
            }

            if let Some(sort_mode) = parse_sort_directive(&token) {
                parsed.sort_mode = Some(sort_mode);
                continue;
            }

            if parse_extension_directive(&token, &mut parsed.extensions) {
                continue;
            }

            if parse_size_directive(&token, &mut parsed.min_bounds, &mut parsed.max_bounds) {
                continue;
            }

            parsed.tokens.push(token.to_lowercase());
        }

        parsed
    }
}

/// Lightweight sortable candidate avoiding `String`/`PathBuf` clones until top-`limit`.
#[derive(Debug, Clone, Copy)]
struct ScoredCandidate {
    node_idx: usize,
    score: u32,
    modified_unix: i64,
    size_bytes: u64,
}

/// Search `tree` using `query` and return up to `query.limit` deterministically ranked [`SearchHit`]s.
///
/// Supports:
/// - Multi-token substring and ordered-subsequence fuzzy matching (`AND` across tokens)
/// - Extension filters (`ext:rs`, `ext:.rs`, `ext:rs,toml`, `*.png`)
/// - Size filters (`>10MB`, `>=10MB`, `<1KB`, `<=500B`, `size:>10MB`, `size:<1KB`)
/// - Sort directives (`sort:recent`, `sort:modified`, `sort:size`, `sort:name`, `sort:relevance`)
/// - Relevance scoring with bounded modified-recency boost and deterministic tie-breaking
pub fn search(tree: &DiskTree, query: &SearchQuery) -> Vec<SearchHit> {
    search_with_sort(tree, query, None)
}

/// Search `tree` using `query` and an optional explicit [`SearchSortMode`] override.
///
/// When `sort_override` is `None`, any inline `sort:...` directive in `query.text` is used,
/// defaulting to [`SearchSortMode::Relevance`].
pub fn search_with_sort(
    tree: &DiskTree,
    query: &SearchQuery,
    sort_override: Option<SearchSortMode>,
) -> Vec<SearchHit> {
    if query.limit == 0 || tree.is_empty() || (!query.include_dirs && !query.include_files) {
        return Vec::new();
    }

    let regex_filter = if query.use_regex {
        let raw = FilterOptions::extract_regex_pattern(&query.text).unwrap_or(query.text.trim());
        if raw.is_empty() {
            None
        } else {
            match RegexBuilder::new(raw)
                .case_insensitive(true)
                .size_limit(1 << 20)
                .build()
            {
                Ok(re) => Some(re),
                Err(_) => return Vec::new(),
            }
        }
    } else if let Some(pat) = FilterOptions::extract_regex_pattern(&query.text) {
        match RegexBuilder::new(pat)
            .case_insensitive(true)
            .size_limit(1 << 20)
            .build()
        {
            Ok(re) => Some(re),
            Err(_) => return Vec::new(),
        }
    } else {
        None
    };

    let parsed = ParsedQuery::parse(&query.text);
    let sort_mode = sort_override.or(parsed.sort_mode).unwrap_or_default();

    let max_modified_unix = tree
        .nodes
        .iter()
        .map(|entry| entry.modified_unix)
        .max()
        .unwrap_or(0);

    let mut candidates = Vec::new();

    match query.root_scope {
        Some(scope_id) if scope_id != tree.root => {
            if tree.get(scope_id).is_none() {
                return Vec::new();
            }
            let mut stack = vec![scope_id];
            while let Some(node_id) = stack.pop() {
                let Some(entry) = tree.get(node_id) else {
                    continue;
                };
                if let Some(candidate) = evaluate_entry(
                    entry,
                    node_id.0,
                    query,
                    &parsed,
                    regex_filter.as_ref(),
                    max_modified_unix,
                ) {
                    candidates.push(candidate);
                }
                for &child_id in &entry.children {
                    stack.push(child_id);
                }
            }
        }
        _ => {
            for (idx, entry) in tree.nodes.iter().enumerate() {
                if let Some(candidate) = evaluate_entry(
                    entry,
                    idx,
                    query,
                    &parsed,
                    regex_filter.as_ref(),
                    max_modified_unix,
                ) {
                    candidates.push(candidate);
                }
            }
        }
    }

    if candidates.is_empty() {
        return Vec::new();
    }

    let cmp = |a: &ScoredCandidate, b: &ScoredCandidate| compare_candidates(tree, a, b, sort_mode);

    if candidates.len() > query.limit {
        let nth = query.limit;
        candidates.select_nth_unstable_by(nth, cmp);
        candidates.truncate(query.limit);
    }
    candidates.sort_unstable_by(cmp);

    candidates
        .into_iter()
        .filter_map(|cand| {
            let entry = tree.nodes.get(cand.node_idx)?;
            Some(SearchHit {
                node_id: entry.id,
                name: entry.name.clone(),
                path: entry.path.clone(),
                is_dir: entry.is_dir,
                size_bytes: entry.size_bytes,
                category: entry.category,
                score: cand.score,
            })
        })
        .collect()
}

/// Deterministically rank an existing slice of [`SearchHit`]s by descending relevance score,
/// breaking ties by case-insensitive name, exact path, and [`NodeId`].
pub fn rank_hits(hits: &mut [SearchHit]) {
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| compare_ascii_ci_then_exact(&a.name, &b.name))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.node_id.cmp(&b.node_id))
    });
}

#[inline]
fn compare_candidates(
    tree: &DiskTree,
    a: &ScoredCandidate,
    b: &ScoredCandidate,
    sort_mode: SearchSortMode,
) -> Ordering {
    let entry_a = &tree.nodes[a.node_idx];
    let entry_b = &tree.nodes[b.node_idx];

    match sort_mode {
        SearchSortMode::Relevance => b
            .score
            .cmp(&a.score)
            .then_with(|| b.modified_unix.cmp(&a.modified_unix))
            .then_with(|| entry_a.path.cmp(&entry_b.path))
            .then_with(|| a.node_idx.cmp(&b.node_idx)),
        SearchSortMode::ModifiedDesc => b
            .modified_unix
            .cmp(&a.modified_unix)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| entry_a.path.cmp(&entry_b.path))
            .then_with(|| a.node_idx.cmp(&b.node_idx)),
        SearchSortMode::SizeDesc => b
            .size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| b.modified_unix.cmp(&a.modified_unix))
            .then_with(|| entry_a.path.cmp(&entry_b.path))
            .then_with(|| a.node_idx.cmp(&b.node_idx)),
        SearchSortMode::NameAsc => compare_ascii_ci_then_exact(&entry_a.name, &entry_b.name)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| entry_a.path.cmp(&entry_b.path))
            .then_with(|| a.node_idx.cmp(&b.node_idx)),
    }
}

#[inline]
fn compare_ascii_ci_then_exact(a: &str, b: &str) -> Ordering {
    for (ba, bb) in a.bytes().zip(b.bytes()) {
        let la = ba.to_ascii_lowercase();
        let lb = bb.to_ascii_lowercase();
        if la != lb {
            return la.cmp(&lb);
        }
    }
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

#[inline]
fn evaluate_entry(
    entry: &FileEntry,
    node_idx: usize,
    query: &SearchQuery,
    parsed: &ParsedQuery,
    regex_filter: Option<&Regex>,
    max_modified_unix: i64,
) -> Option<ScoredCandidate> {
    if entry.is_dir && !query.include_dirs {
        return None;
    }
    if !entry.is_dir && !query.include_files {
        return None;
    }
    if let Some(cat) = query.category_filter {
        if entry.category != cat {
            return None;
        }
    }
    if let Some(cat) = query.quick_filter.category() {
        if entry.is_dir || entry.category != cat {
            return None;
        }
    }

    let effective_min = match (query.min_size_bytes, query.quick_filter.min_size_bytes()) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    if let Some(min_size) = effective_min {
        if entry.size_bytes < min_size {
            return None;
        }
    }
    if let Some(max_size) = query.max_size_bytes {
        if entry.size_bytes > max_size {
            return None;
        }
    }
    for bound in &parsed.min_bounds {
        if !bound.satisfies_min(entry.size_bytes) {
            return None;
        }
    }
    for bound in &parsed.max_bounds {
        if !bound.satisfies_max(entry.size_bytes) {
            return None;
        }
    }

    if !parsed.extensions.is_empty() && !matches_extensions(entry, &parsed.extensions) {
        return None;
    }

    let match_score = if let Some(re) = regex_filter {
        let path_str = entry.path.to_string_lossy();
        if re.is_match(&entry.name) {
            8_000
        } else if re.is_match(&path_str) {
            4_500
        } else {
            return None;
        }
    } else if parsed.tokens.is_empty() {
        1_000
    } else {
        score_tokens(entry, &parsed.tokens)?
    };

    let recency = recency_bonus(entry.modified_unix, max_modified_unix);
    let score = match_score.saturating_add(recency);

    Some(ScoredCandidate {
        node_idx,
        score,
        modified_unix: entry.modified_unix,
        size_bytes: entry.size_bytes,
    })
}

#[inline]
fn matches_extensions(entry: &FileEntry, extensions: &[String]) -> bool {
    if entry.is_dir {
        return false;
    }
    extensions.iter().any(|ext| {
        if !ext.contains('.') && entry.extension.eq_ignore_ascii_case(ext) {
            return true;
        }
        ends_with_dot_ext_ci(&entry.name, ext)
    })
}

#[inline]
fn ends_with_dot_ext_ci(name: &str, ext: &str) -> bool {
    let nb = name.as_bytes();
    let eb = ext.as_bytes();
    if nb.len() <= eb.len() {
        return false;
    }
    let dot_idx = nb.len() - eb.len() - 1;
    nb[dot_idx] == b'.' && nb[dot_idx + 1..].eq_ignore_ascii_case(eb)
}

#[inline]
fn recency_bonus(modified_unix: i64, max_modified_unix: i64) -> u32 {
    if modified_unix <= 0 || max_modified_unix <= 0 {
        return 0;
    }
    let age_secs = max_modified_unix.saturating_sub(modified_unix).max(0) as u64;
    if age_secs <= 3_600 {
        500
    } else if age_secs <= 86_400 {
        400
    } else if age_secs <= 7 * 86_400 {
        300
    } else if age_secs <= 30 * 86_400 {
        200
    } else if age_secs <= 365 * 86_400 {
        100
    } else {
        0
    }
}

/// Score all free-text tokens against an entry (`AND` semantics).
fn score_tokens(entry: &FileEntry, tokens: &[String]) -> Option<u32> {
    let mut total: u64 = 0;
    let mut name_matches: u32 = 0;

    for token in tokens {
        let has_sep = token.contains('/') || token.contains('\\');
        if !has_sep {
            if let Some(name_score) = score_name_token(token, &entry.name) {
                total += name_score as u64;
                name_matches += 1;
                continue;
            }
        }

        if let Some(path_score) = score_path_token(token, &entry.path) {
            total += path_score as u64;
            continue;
        }

        return None;
    }

    let count = tokens.len() as u64;
    let mut avg = (total / count) as u32;

    if name_matches as usize == tokens.len() && tokens.len() > 1 {
        avg = avg.saturating_add(400);
    }

    if !entry.is_dir {
        avg = avg.saturating_add(25);
    }

    Some(avg)
}

/// Score a single lowercased token against a file/folder name.
///
/// Tier hierarchy:
/// - Exact match: ~10_000
/// - Prefix match: ~7_500
/// - Word/segment boundary contiguous substring: ~6_000
/// - General contiguous substring: ~4_500
/// - Ordered subsequence fuzzy match: ~2_000..3_600
fn score_name_token(token_lower: &str, name: &str) -> Option<u32> {
    if token_lower.is_empty() {
        return Some(1_000);
    }
    if token_lower.is_ascii() && name.is_ascii() {
        return score_name_ascii(token_lower.as_bytes(), name.as_bytes());
    }
    score_name_unicode(token_lower, name)
}

fn score_name_ascii(needle: &[u8], haystack: &[u8]) -> Option<u32> {
    if needle.len() > haystack.len() {
        return None;
    }

    if haystack.len() == needle.len() && haystack.eq_ignore_ascii_case(needle) {
        return Some(10_000);
    }

    let len_penalty = ((haystack.len() - needle.len()) as u32).min(400) * 3;

    // Fast check for prefix match.
    if haystack[..needle.len()].eq_ignore_ascii_case(needle) {
        return Some(7_500_u32.saturating_sub(len_penalty));
    }

    // Check contiguous substring matches, preferring boundary-aligned occurrences.
    let mut best_substr: Option<(usize, bool)> = None;
    let limit = haystack.len() - needle.len();
    for pos in 0..=limit {
        if haystack[pos..pos + needle.len()].eq_ignore_ascii_case(needle) {
            let at_boundary = is_ascii_boundary(haystack, pos);
            match best_substr {
                None => best_substr = Some((pos, at_boundary)),
                Some((_, prev_boundary)) if !prev_boundary && at_boundary => {
                    best_substr = Some((pos, true));
                }
                _ => {}
            }
            if at_boundary {
                break;
            }
        }
    }

    if let Some((pos, at_boundary)) = best_substr {
        let base: u32 = if at_boundary { 6_000 } else { 4_500 };
        let pos_penalty = (pos as u32).min(200) * 4;
        return Some(base.saturating_sub(pos_penalty).saturating_sub(len_penalty));
    }

    // Ordered subsequence fuzzy match.
    let mut ni = 0usize;
    let mut first_pos: Option<usize> = None;
    let mut last_pos = 0usize;
    let mut prev_match_pos: Option<usize> = None;
    let mut consecutive_hits: u32 = 0;
    let mut boundary_hits: u32 = 0;

    for (hi, &hb) in haystack.iter().enumerate() {
        if hb.to_ascii_lowercase() == needle[ni] {
            if first_pos.is_none() {
                first_pos = Some(hi);
            }
            if prev_match_pos == Some(hi.wrapping_sub(1)) {
                consecutive_hits += 1;
            }
            if is_ascii_boundary(haystack, hi) {
                boundary_hits += 1;
            }
            last_pos = hi;
            prev_match_pos = Some(hi);
            ni += 1;
            if ni == needle.len() {
                break;
            }
        }
    }

    if ni < needle.len() {
        return None;
    }

    let span = last_pos.saturating_sub(first_pos.unwrap_or(0)) + 1;
    let extra_gaps = span.saturating_sub(needle.len()) as u32;
    let gap_penalty = extra_gaps.min(200) * 8;
    let first_penalty = (first_pos.unwrap_or(0) as u32).min(100) * 3;
    let bonus = consecutive_hits * 120 + boundary_hits * 160;

    let score = 2_000_u32
        .saturating_add(bonus)
        .saturating_sub(gap_penalty)
        .saturating_sub(first_penalty)
        .saturating_sub(len_penalty / 2);

    Some(score.max(500))
}

#[inline]
fn is_ascii_boundary(haystack: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    let prev = haystack[pos - 1];
    let curr = haystack[pos];
    matches!(prev, b'_' | b'-' | b'.' | b' ' | b'/' | b'\\')
        || (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
        || (!prev.is_ascii_digit() && curr.is_ascii_digit())
}

fn score_name_unicode(token_lower: &str, name: &str) -> Option<u32> {
    let needle: Vec<char> = token_lower.chars().collect();
    let hay: Vec<char> = name.chars().flat_map(|c| c.to_lowercase()).collect();

    if needle.len() > hay.len() {
        return None;
    }
    if hay == needle {
        return Some(10_000);
    }

    let len_penalty = ((hay.len() - needle.len()) as u32).min(400) * 3;
    if hay.starts_with(&needle) {
        return Some(7_500_u32.saturating_sub(len_penalty));
    }

    for pos in 0..=hay.len() - needle.len() {
        if hay[pos..pos + needle.len()] == needle[..] {
            let pos_penalty = (pos as u32).min(200) * 4;
            return Some(
                4_500_u32
                    .saturating_sub(pos_penalty)
                    .saturating_sub(len_penalty),
            );
        }
    }

    let mut ni = 0usize;
    let mut first_pos: Option<usize> = None;
    let mut last_pos = 0usize;
    let mut consecutive_hits: u32 = 0;
    let mut prev_pos: Option<usize> = None;

    for (hi, &hc) in hay.iter().enumerate() {
        if hc == needle[ni] {
            if first_pos.is_none() {
                first_pos = Some(hi);
            }
            if prev_pos == Some(hi.wrapping_sub(1)) {
                consecutive_hits += 1;
            }
            last_pos = hi;
            prev_pos = Some(hi);
            ni += 1;
            if ni == needle.len() {
                break;
            }
        }
    }

    if ni < needle.len() {
        return None;
    }

    let span = last_pos.saturating_sub(first_pos.unwrap_or(0)) + 1;
    let gap_penalty = (span.saturating_sub(needle.len()) as u32).min(200) * 8;
    let score = 2_000_u32
        .saturating_add(consecutive_hits * 120)
        .saturating_sub(gap_penalty)
        .saturating_sub(len_penalty / 2);

    Some(score.max(500))
}

/// Score a token against the full path (contiguous substring with `/` and `\` equivalence).
fn score_path_token(token_lower: &str, path: &Path) -> Option<u32> {
    if token_lower.is_empty() {
        return Some(1_000);
    }

    if token_lower.is_ascii() {
        let path_bytes = path.as_os_str().as_encoded_bytes();
        let needle = token_lower.as_bytes();
        if needle.len() > path_bytes.len() {
            return None;
        }
        let limit = path_bytes.len() - needle.len();
        for pos in 0..=limit {
            let window = &path_bytes[pos..pos + needle.len()];
            let matched = window.iter().zip(needle.iter()).all(|(&hb, &nb)| {
                let lh = hb.to_ascii_lowercase();
                (lh == nb) || ((lh == b'/' || lh == b'\\') && (nb == b'/' || nb == b'\\'))
            });
            if matched {
                let tail_distance = (path_bytes.len() - (pos + needle.len())) as u32;
                let penalty = tail_distance.min(300) * 2;
                return Some(3_000_u32.saturating_sub(penalty).max(700));
            }
        }
        return None;
    }

    let path_norm = path.to_string_lossy().to_lowercase().replace('\\', "/");
    let token_norm = token_lower.replace('\\', "/");
    path_norm.find(&token_norm).map(|pos| {
        let tail_distance = path_norm.len().saturating_sub(pos + token_norm.len()) as u32;
        3_000_u32
            .saturating_sub(tail_distance.min(300) * 2)
            .max(700)
    })
}

fn split_query_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in raw.chars() {
        match ch {
            '"' => {
                if in_quotes {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                    in_quotes = false;
                } else {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                    in_quotes = true;
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }

    if !current.is_empty() {
        tokens.push(current);
    }

    tokens
}

fn parse_sort_directive(token: &str) -> Option<SearchSortMode> {
    let lower = token.to_ascii_lowercase();
    let rest = lower.strip_prefix("sort:")?;
    match rest {
        "recent" | "modified" | "newest" | "mtime" => Some(SearchSortMode::ModifiedDesc),
        "size" | "largest" => Some(SearchSortMode::SizeDesc),
        "name" | "alpha" => Some(SearchSortMode::NameAsc),
        "relevance" | "score" => Some(SearchSortMode::Relevance),
        _ => None,
    }
}

fn parse_extension_directive(token: &str, out: &mut Vec<String>) -> bool {
    let lower = token.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("ext:") {
        let mut added = false;
        for part in rest.split(',') {
            let trimmed = part.trim().trim_start_matches('.');
            if !trimmed.is_empty() && !trimmed.contains('*') && !trimmed.contains('?') {
                out.push(trimmed.to_string());
                added = true;
            }
        }
        return added;
    }

    if let Some(rest) = lower.strip_prefix("*.") {
        let trimmed = rest.trim().trim_start_matches('.');
        if !trimmed.is_empty() && !trimmed.contains('*') && !trimmed.contains('?') {
            out.push(trimmed.to_string());
            return true;
        }
    }

    false
}

fn parse_size_directive(
    token: &str,
    min_bounds: &mut Vec<SizeBound>,
    max_bounds: &mut Vec<SizeBound>,
) -> bool {
    let trimmed = token.trim();
    let expr = trimmed
        .strip_prefix("size:")
        .or_else(|| trimmed.strip_prefix("SIZE:"))
        .unwrap_or(trimmed);

    if let Some(rest) = expr.strip_prefix(">=") {
        if let Some(bytes) = parse_human_size(rest) {
            min_bounds.push(SizeBound {
                value: bytes,
                exclusive: false,
            });
            return true;
        }
    } else if let Some(rest) = expr.strip_prefix('>') {
        if let Some(bytes) = parse_human_size(rest) {
            min_bounds.push(SizeBound {
                value: bytes,
                exclusive: true,
            });
            return true;
        }
    } else if let Some(rest) = expr.strip_prefix("<=") {
        if let Some(bytes) = parse_human_size(rest) {
            max_bounds.push(SizeBound {
                value: bytes,
                exclusive: false,
            });
            return true;
        }
    } else if let Some(rest) = expr.strip_prefix('<') {
        if let Some(bytes) = parse_human_size(rest) {
            max_bounds.push(SizeBound {
                value: bytes,
                exclusive: true,
            });
            return true;
        }
    } else if let Some(rest) = expr.strip_prefix('=') {
        if let Some(bytes) = parse_human_size(rest) {
            min_bounds.push(SizeBound {
                value: bytes,
                exclusive: false,
            });
            max_bounds.push(SizeBound {
                value: bytes,
                exclusive: false,
            });
            return true;
        }
    } else if trimmed.len() != expr.len() {
        // Explicit `size:10MB` without operator means exact size match.
        if let Some(bytes) = parse_human_size(expr) {
            min_bounds.push(SizeBound {
                value: bytes,
                exclusive: false,
            });
            max_bounds.push(SizeBound {
                value: bytes,
                exclusive: false,
            });
            return true;
        }
    }

    false
}

fn parse_human_size(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }

    let split_idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num_str, unit_str) = s.split_at(split_idx);
    if num_str.is_empty() {
        return None;
    }

    let multiplier: u64 = match unit_str.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024_u64.pow(4),
        _ => return None,
    };

    if let Ok(int_val) = num_str.parse::<u64>() {
        return int_val.checked_mul(multiplier);
    }

    let float_val: f64 = num_str.parse().ok()?;
    if !float_val.is_finite() || float_val < 0.0 {
        return None;
    }
    let scaled = (float_val * multiplier as f64).round();
    if scaled > u64::MAX as f64 {
        return None;
    }
    Some(scaled as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileCategory, NodeId};
    use std::path::PathBuf;

    fn add_file(
        tree: &mut DiskTree,
        parent: NodeId,
        name: &str,
        size_bytes: u64,
        modified_unix: i64,
    ) -> NodeId {
        let parent_path = tree
            .get(parent)
            .map(|p| p.path.clone())
            .unwrap_or_else(|| PathBuf::from("C:/root"));
        let path = parent_path.join(name);
        let ext = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let category = FileCategory::from_extension(&ext);
        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: name.to_string(),
            path,
            parent: Some(parent),
            is_dir: false,
            size_bytes,
            allocated_bytes: size_bytes,
            modified_unix,
            extension: ext,
            category,
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        })
    }

    fn add_dir(tree: &mut DiskTree, parent: NodeId, name: &str, modified_unix: i64) -> NodeId {
        let parent_path = tree
            .get(parent)
            .map(|p| p.path.clone())
            .unwrap_or_else(|| PathBuf::from("C:/root"));
        let path = parent_path.join(name);
        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: name.to_string(),
            path,
            parent: Some(parent),
            is_dir: true,
            size_bytes: 0,
            allocated_bytes: 0,
            modified_unix,
            extension: String::new(),
            category: FileCategory::Other,
            children: Vec::new(),
            file_count: 0,
            dir_count: 0,
        })
    }

    fn build_sample_tree() -> (DiskTree, NodeId, NodeId) {
        let mut tree = DiskTree::new(PathBuf::from("C:/project"));
        let root = tree.root;
        let src_dir = add_dir(&mut tree, root, "src", 1_700_000_000);
        let assets_dir = add_dir(&mut tree, root, "assets", 1_700_000_000);

        add_file(&mut tree, src_dir, "search.rs", 4_200, 1_700_005_000);
        add_file(
            &mut tree,
            src_dir,
            "search_engine_helper.rs",
            8_400,
            1_700_001_000,
        );
        add_file(&mut tree, src_dir, "my_long_report.rs", 512, 1_700_002_000);
        add_file(&mut tree, src_dir, "duplicates.rs", 6_400, 1_700_004_000);
        add_file(&mut tree, assets_dir, "logo.png", 900, 1_700_003_000);
        add_file(
            &mut tree,
            assets_dir,
            "wallpaper_4k.png",
            12 * 1024 * 1024,
            1_700_006_000,
        );
        add_file(
            &mut tree,
            assets_dir,
            "archive.zip",
            25 * 1024 * 1024,
            1_690_000_000,
        );

        (tree, src_dir, assets_dir)
    }

    #[test]
    fn fuzzy_scoring_ranks_exact_over_prefix_substring_and_subsequence() {
        let mut tree = DiskTree::new(PathBuf::from("C:/bench"));
        let root = tree.root;
        let ts = 1_700_000_000;
        add_file(&mut tree, root, "src_extra_alpha_test.txt", 100, ts);
        add_file(&mut tree, root, "my_search_file.txt", 100, ts);
        add_file(&mut tree, root, "search_utils.txt", 100, ts);
        add_file(&mut tree, root, "search", 100, ts);

        let hits = search(
            &tree,
            &SearchQuery {
                text: "search".to_string(),
                include_dirs: false,
                ..Default::default()
            },
        );
        let names: Vec<&str> = hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names[0], "search");
        assert_eq!(names[1], "search_utils.txt");
        assert_eq!(names[2], "my_search_file.txt");

        // Ordered subsequence `mlr` matches `my_long_report.rs`.
        let (sample, _, _) = build_sample_tree();
        let fuzzy_hits = search(
            &sample,
            &SearchQuery {
                text: "mlr".to_string(),
                include_dirs: false,
                ..Default::default()
            },
        );
        assert_eq!(fuzzy_hits.len(), 1);
        assert_eq!(fuzzy_hits[0].name, "my_long_report.rs");
    }

    #[test]
    fn extension_filters_support_ext_and_glob_syntax() {
        let (tree, _, _) = build_sample_tree();

        let rs_hits = search(
            &tree,
            &SearchQuery {
                text: "ext:rs".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(rs_hits.len(), 4);
        assert!(rs_hits.iter().all(|h| h.name.ends_with(".rs")));

        let png_hits = search(
            &tree,
            &SearchQuery {
                text: "*.png".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(png_hits.len(), 2);
        assert!(png_hits.iter().all(|h| h.name.ends_with(".png")));
    }

    #[test]
    fn size_filters_parse_human_units_and_bounds() {
        let (tree, _, _) = build_sample_tree();

        let big_hits = search(
            &tree,
            &SearchQuery {
                text: ">10MB".to_string(),
                include_dirs: false,
                ..Default::default()
            },
        );
        let big_names: Vec<&str> = big_hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(big_names.len(), 2);
        assert!(big_names.contains(&"wallpaper_4k.png"));
        assert!(big_names.contains(&"archive.zip"));

        let tiny_hits = search(
            &tree,
            &SearchQuery {
                text: "<1KB".to_string(),
                include_dirs: false,
                ..Default::default()
            },
        );
        let tiny_names: Vec<&str> = tiny_hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(tiny_names.len(), 2);
        assert!(tiny_names.contains(&"my_long_report.rs"));
        assert!(tiny_names.contains(&"logo.png"));

        // Combined extension + size filter + multi-token.
        let combo = search(
            &tree,
            &SearchQuery {
                text: "*.png >10MB wall 4k".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(combo.len(), 1);
        assert_eq!(combo[0].name, "wallpaper_4k.png");
    }

    #[test]
    fn recency_sorting_and_deterministic_rank_hits() {
        let mut tree = DiskTree::new(PathBuf::from("C:/recency"));
        let root = tree.root;
        add_file(&mut tree, root, "alpha.log", 200, 1_700_000_010);
        add_file(&mut tree, root, "beta.log", 200, 1_700_050_000);
        add_file(&mut tree, root, "gamma.log", 200, 1_700_000_500);

        let hits = search(
            &tree,
            &SearchQuery {
                text: "ext:log sort:recent".to_string(),
                include_dirs: false,
                ..Default::default()
            },
        );
        let ordered: Vec<&str> = hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(ordered, vec!["beta.log", "gamma.log", "alpha.log"]);

        // Test limit truncation and deterministic rank_hits.
        let mut manual = vec![
            SearchHit {
                node_id: NodeId(3),
                name: "z.txt".to_string(),
                path: PathBuf::from("C:/z.txt"),
                is_dir: false,
                size_bytes: 10,
                category: FileCategory::Document,
                score: 500,
            },
            SearchHit {
                node_id: NodeId(1),
                name: "a.txt".to_string(),
                path: PathBuf::from("C:/a.txt"),
                is_dir: false,
                size_bytes: 10,
                category: FileCategory::Document,
                score: 500,
            },
            SearchHit {
                node_id: NodeId(2),
                name: "top.txt".to_string(),
                path: PathBuf::from("C:/top.txt"),
                is_dir: false,
                size_bytes: 10,
                category: FileCategory::Document,
                score: 900,
            },
        ];
        rank_hits(&mut manual);
        assert_eq!(manual[0].name, "top.txt");
        assert_eq!(manual[1].name, "a.txt");
        assert_eq!(manual[2].name, "z.txt");
    }

    #[test]
    fn root_scope_and_multi_token_path_matching() {
        let (tree, src_dir, _assets_dir) = build_sample_tree();

        let scoped = search(
            &tree,
            &SearchQuery {
                text: "ext:rs".to_string(),
                root_scope: Some(src_dir),
                limit: 2,
                ..Default::default()
            },
        );
        assert_eq!(scoped.len(), 2);

        let path_match = search(
            &tree,
            &SearchQuery {
                text: "assets logo".to_string(),
                include_dirs: false,
                ..Default::default()
            },
        );
        assert_eq!(path_match.len(), 1);
        assert_eq!(path_match[0].name, "logo.png");
    }

    #[test]
    fn edge_cases_unicode_quotes_sort_modes_and_contradictory_bounds() {
        let mut tree = DiskTree::new(PathBuf::from("C:/edge"));
        let root = tree.root;
        add_file(&mut tree, root, "Äpfel Bericht.txt", 1_536, 1_700_000_000);
        add_file(&mut tree, root, "Beta.txt", 4_096, 1_700_000_100);
        add_file(&mut tree, root, "Alpha.txt", 2_048, 1_700_000_200);

        let unicode_hits = search(
            &tree,
            &SearchQuery {
                text: "\"äpfel bericht\" >=1.5KB".to_string(),
                include_dirs: false,
                ..Default::default()
            },
        );
        assert_eq!(unicode_hits.len(), 1);
        assert_eq!(unicode_hits[0].name, "Äpfel Bericht.txt");

        let by_size = search_with_sort(
            &tree,
            &SearchQuery {
                text: "ext:txt".to_string(),
                include_dirs: false,
                ..Default::default()
            },
            Some(SearchSortMode::SizeDesc),
        );
        let size_names: Vec<&str> = by_size.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            size_names,
            vec!["Beta.txt", "Alpha.txt", "Äpfel Bericht.txt"]
        );

        let empty_limit = search(
            &tree,
            &SearchQuery {
                text: "txt".to_string(),
                limit: 0,
                ..Default::default()
            },
        );
        assert!(empty_limit.is_empty());

        let impossible = search(
            &tree,
            &SearchQuery {
                text: ">10MB <1KB".to_string(),
                ..Default::default()
            },
        );
        assert!(impossible.is_empty());
    }

    #[test]
    fn quick_filter_chips_and_regex_queries_work_cleanly() {
        let (tree, _, _) = build_sample_tree();

        let code_hits = search(
            &tree,
            &SearchQuery {
                text: String::new(),
                quick_filter: crate::types::QuickFilterChip::Code,
                ..Default::default()
            },
        );
        assert_eq!(code_hits.len(), 4);
        assert!(code_hits.iter().all(|h| !h.is_dir));

        let regex_hits = search(
            &tree,
            &SearchQuery {
                text: "re:^search.*\\.rs$".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(regex_hits.len(), 2);

        let slash_hits = search(
            &tree,
            &SearchQuery {
                text: "/wallpaper_4k|archive/".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(slash_hits.len(), 2);
    }
}
