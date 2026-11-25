//! `dispatch_tool` (src/mcp/server/mod.rs) routes every callable tool name
//! through one `match`, and the unified index-freshness gate in front of it
//! keys off two hand-mirrored lists (`GATED_TOOLS` / `ADMIN_TOOLS`) so that an
//! unknown name fails fast before any indexing work happens.
//!
//! Nothing in the compiler ties those lists to the route. Add an arm without
//! listing it and every call to the new tool answers "Unknown tool"; list a
//! name without an arm and a typo silently rides the gate into the fallback.
//! Both directions are pinned here by reading the source — the same approach
//! tests/freshness_parity.rs takes for its hand-lists.

use std::collections::BTreeSet;
use std::fs;

/// Every `"snake_case"` literal inside `text`, in order, as a scan (not a token
/// split) so surrounding `&[`, `|`, `=>`, `.into()` or a rustfmt reflow cannot hide
/// an entry. Prose and format strings (uppercase, spaces, `{}`) are rejected.
fn quoted_idents(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || loop {
        let open = rest.find('"')?;
        let after = &rest[open + 1..];
        let close = after.find('"')?;
        let inner = &after[..close];
        rest = &after[close + 1..];
        if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
            return Some(inner);
        }
    })
}

/// Tool names spelled in the route `match name { … }` inside `fn dispatch_tool`.
fn dispatch_route_arms(src: &str) -> BTreeSet<&str> {
    let fn_start = src
        .find("fn dispatch_tool(")
        .expect("fn dispatch_tool not found — renamed?");
    let body = &src[fn_start..];
    let match_start = body
        .find("match name {")
        .expect("route `match name {` not found inside dispatch_tool");
    let mut depth = 0usize;
    let mut end = None;
    for (i, ch) in body[match_start..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(match_start + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end.expect("unterminated route match");
    quoted_idents(&body[match_start..end]).collect()
}

/// Tool names spelled in `const <name>: &[&str] = … [ … ];` (mod.rs), whatever
/// line shape rustfmt currently gives the declaration.
fn const_list<'a>(src: &'a str, name: &str) -> BTreeSet<&'a str> {
    let decl = format!("const {name}: &[&str] =");
    let start = src
        .find(&decl)
        .unwrap_or_else(|| panic!("`{decl}` not found in mod.rs — renamed?"));
    let after_decl = start + decl.len();
    let open = src[after_decl..]
        .find('[')
        .unwrap_or_else(|| panic!("`{decl}` has no list opener"));
    let list_from = after_decl + open + 1;
    let close = src[list_from..]
        .find("];\n")
        .unwrap_or_else(|| panic!("`{decl}` list is never closed with `];`"));
    quoted_idents(&src[list_from..list_from + close]).collect()
}

fn gate_lists(src: &str) -> (BTreeSet<&str>, BTreeSet<&str>, BTreeSet<&str>) {
    // First definition wins for TEST_ONLY_TOOLS: the #[cfg(test)] one carries
    // the panic-injection name; its #[cfg(not(test))] twin is the empty
    // release list.
    (
        const_list(src, "GATED_TOOLS"),
        const_list(src, "ADMIN_TOOLS"),
        const_list(src, "TEST_ONLY_TOOLS"),
    )
}

#[test]
fn gate_lists_partition_the_dispatch_arms() {
    let src = fs::read_to_string("src/mcp/server/mod.rs").expect("read src/mcp/server/mod.rs");
    let arms = dispatch_route_arms(&src);
    assert!(
        arms.len() >= 17,
        "parsed only {arms:?} from the route match — the parse, not the route, is what broke"
    );
    let (gated, admin, test_only) = gate_lists(&src);
    let overlap: Vec<&str> = gated.intersection(&admin).copied().collect();
    assert!(
        overlap.is_empty(),
        "listed as both gated and admin: {overlap:?} — each arm has exactly one gate disposition"
    );
    let mut covered = gated.clone();
    covered.extend(admin.iter().copied());
    covered.extend(test_only.iter().copied());
    let unlisted: Vec<&str> = arms.difference(&covered).copied().collect();
    assert!(
        unlisted.is_empty(),
        "routed by dispatch_tool but in neither GATED_TOOLS nor ADMIN_TOOLS: {unlisted:?} — the \
         fast-fail check runs BEFORE the route, so every call to these names now answers \
         \"Unknown tool\". Add each to GATED_TOOLS (data tool) or ADMIN_TOOLS."
    );
    let unrouted: Vec<&str> = covered.difference(&arms).copied().collect();
    assert!(
        unrouted.is_empty(),
        "listed in a gate list but not routed by dispatch_tool: {unrouted:?} — fix the spelling \
         or drop the entry; a stale name here hides nothing and misleads the next reader"
    );
}

/// Permanent negative control: dropping a routed name from a working copy of
/// GATED_TOOLS must make the guard report it as unlisted. Proves the guard
/// fires on a real omission without mutating the shared src on disk.
#[test]
fn gate_lists_guard_detects_drift() {
    let src = fs::read_to_string("src/mcp/server/mod.rs").expect("read src/mcp/server/mod.rs");
    let broken = src.replacen("        \"find_dead_code\",\n    ];", "    ];", 1);
    assert_ne!(
        broken, src,
        "negative control never applied — the GATED_TOOLS tail anchor drifted"
    );
    let arms = dispatch_route_arms(&broken);
    let (gated, admin, test_only) = gate_lists(&broken);
    let mut covered = gated;
    covered.extend(admin);
    covered.extend(test_only);
    let unlisted: Vec<&str> = arms.difference(&covered).copied().collect();
    assert!(
        unlisted.contains(&"find_dead_code"),
        "negative control failed: dropping find_dead_code from GATED_TOOLS should report it \
         unlisted, got {unlisted:?}"
    );
}
