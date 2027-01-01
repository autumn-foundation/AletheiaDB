//! Documentation validation tests for AGENTS.md
//!
//! These tests verify that key documentation sections contain required content.
//! This is a TDD approach to ensure documentation is complete and accurate.

use std::fs;

/// Test that AGENTS.md includes recovery guarantees in the Architecture Principles section
#[test]
fn test_agents_md_includes_recovery_guarantees() {
    let content = fs::read_to_string("AGENTS.md").expect("Failed to read AGENTS.md");

    // Verify recovery guarantees are documented
    assert!(
        content.contains("Recovery") || content.contains("recovery"),
        "AGENTS.md should mention recovery guarantees"
    );

    // Verify durability modes are explained with recovery context
    assert!(
        content.contains("Synchronous")
            && content.contains("GroupCommit")
            && content.contains("Async"),
        "AGENTS.md should document all durability modes (Synchronous, GroupCommit, Async)"
    );

    // Verify WAL recovery is mentioned in the correctness/ACID section
    // Look for a section that discusses ACID or correctness guarantees
    let has_acid_section = content.contains("ACID") || content.contains("Correctness");
    assert!(
        has_acid_section,
        "AGENTS.md should have an ACID or Correctness section"
    );
}

/// Test that AGENTS.md includes recovery flow in the Hybrid Storage Architecture section
#[test]
fn test_agents_md_includes_recovery_flow() {
    let content = fs::read_to_string("AGENTS.md").expect("Failed to read AGENTS.md");

    // Find the "Hybrid Storage" section to test its content, which is more robust
    // than searching from the first occurrence of "WAL".
    let hybrid_storage_heading = "### Hybrid Storage";
    let next_heading = "## Rust Coding Standards";

    let section_start = content
        .find(hybrid_storage_heading)
        .expect("Hybrid Storage section not found in AGENTS.md");

    let section_end = content[section_start..]
        .find(next_heading)
        .map(|i| section_start + i)
        .unwrap_or_else(|| content.len());

    let hybrid_storage_section = &content[section_start..section_end];

    // Verify recovery flow is documented in this section
    assert!(
        hybrid_storage_section.contains("Recovery Flow"),
        "Hybrid Storage section should contain 'Recovery Flow'"
    );
    assert!(
        hybrid_storage_section.contains("Replay WAL") || hybrid_storage_section.contains("Replay"),
        "Hybrid Storage section should mention 'Replay WAL' or 'Replay'"
    );
}

/// Test that AGENTS.md includes recovery benchmarks in the Testing Requirements section
#[test]
fn test_agents_md_includes_recovery_benchmarks() {
    let content = fs::read_to_string("AGENTS.md").expect("Failed to read AGENTS.md");

    // Verify there's a testing or benchmarks section
    assert!(
        content.contains("bench") || content.contains("Benchmark"),
        "AGENTS.md should mention benchmarks"
    );

    // Verify recovery is mentioned in testing context
    // This could be in the form of "just bench" commands, benchmark descriptions, etc.
    let has_benchmark_command = content.contains("just bench");
    assert!(
        has_benchmark_command,
        "AGENTS.md should document the 'just bench' command"
    );
}

/// Test that AGENTS.md references the WAL.md documentation
#[test]
fn test_agents_md_references_wal_documentation() {
    let content = fs::read_to_string("AGENTS.md").expect("Failed to read AGENTS.md");

    // Verify WAL.md is referenced
    assert!(
        content.contains("docs/WAL.md") || content.contains("WAL.md"),
        "AGENTS.md should reference docs/WAL.md for detailed WAL documentation"
    );
}

/// Test that AGENTS.md mentions checkpoint-based recovery
#[test]
fn test_agents_md_mentions_checkpoint_recovery() {
    let content = fs::read_to_string("AGENTS.md").expect("Failed to read AGENTS.md");

    // Verify checkpoints are mentioned (for recovery optimization)
    assert!(
        content.contains("checkpoint") || content.contains("Checkpoint"),
        "AGENTS.md should mention checkpoints for recovery optimization"
    );
}

/// Integration test: Verify all recovery-related content is present
#[test]
fn test_agents_md_recovery_content_complete() {
    let content = fs::read_to_string("AGENTS.md").expect("Failed to read AGENTS.md");

    // Checklist of required recovery topics
    let required_topics = vec![
        ("ACID", "ACID guarantees"),
        ("durability", "Durability guarantees"),
        ("WAL", "Write-Ahead Log"),
        ("recovery", "Recovery mechanisms"),
    ];

    for (keyword, description) in required_topics {
        assert!(
            content.to_lowercase().contains(&keyword.to_lowercase()),
            "AGENTS.md should include information about: {description}"
        );
    }
}

/// Some agents read only `AGENTS.md`, so a rule that lands in `CLAUDE.md`
/// alone is lost to them.
#[test]
fn claude_md_only_imports_agents_md() {
    let text = fs::read_to_string("CLAUDE.md").expect("Failed to read CLAUDE.md");
    assert!(
        text.lines().any(|line| line.trim_end() == "@AGENTS.md"),
        "CLAUDE.md lost its `@AGENTS.md` import"
    );
    let rules: Vec<&str> = text
        .lines()
        .filter(|line| {
            ["##", "- ", "* ", "|", "```"]
                .iter()
                .any(|start| line.trim_start().starts_with(start))
        })
        .collect();
    assert!(
        rules.is_empty(),
        "CLAUDE.md holds rules; move them to AGENTS.md: {rules:?}"
    );
}

fn extract_numbered_lock_order(section: &str) -> Vec<String> {
    let mut entries = Vec::new();

    for line in section.lines() {
        let trimmed = line.trim();
        let without_comment = trimmed
            .strip_prefix("//!")
            .or_else(|| trimmed.strip_prefix("//"))
            .unwrap_or(trimmed)
            .trim();

        let Some((number, entry)) = without_comment.split_once(". ") else {
            if !entries.is_empty() && !without_comment.is_empty() {
                break;
            }
            continue;
        };

        if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
            if !entries.is_empty() && !without_comment.is_empty() {
                break;
            }
            continue;
        }

        entries.push(entry.trim().trim_matches('`').to_string());
    }

    entries
}

/// Returns `true` only if `needle` occurs in `haystack` as a standalone phrase
/// -- i.e. not embedded inside a longer word. The character immediately before
/// the match must not be alphabetic and the character immediately after must
/// not be alphabetic.
///
/// This exists so the lock-order assertion below does not false-positive on
/// unrelated prose: the naive `haystack.contains("either order")` also matches
/// the substring inside "neither ordering" (`n[either order]ing`), which
/// appears elsewhere in AGENTS.md. A whole-phrase check still catches a genuine
/// "... in either order" statement while ignoring "neither ordering".
fn contains_whole_phrase(haystack: &str, needle: &str) -> bool {
    haystack.match_indices(needle).any(|(start, matched)| {
        let end = start + matched.len();
        let prev_is_alpha = haystack[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphabetic());
        let next_is_alpha = haystack[end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic());
        !prev_is_alpha && !next_is_alpha
    })
}

/// Test that the lock acquisition order is documented for future write-path changes.
#[test]
fn test_lock_acquisition_order_documented() {
    let agents = fs::read_to_string("AGENTS.md").expect("Failed to read AGENTS.md");
    let write_apply = fs::read_to_string("src/api/transaction/write/apply.rs")
        .expect("Failed to read write apply module");
    let db_mod = fs::read_to_string("src/db.rs").expect("Failed to read db module");

    let expected_order: Vec<String> = [
        "current_timestamp",
        "wal",
        "historical",
        "temporal_indexes",
        "id generators",
        "outgoing",
        "incoming",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    // Scope the AGENTS.md slice to just the "Lock Acquisition Order" subsection
    // (heading -> next markdown heading) so unrelated later prose is not
    // scanned. Without this bound, distant sections such as the Known
    // Limitations wording "so neither ordering can commit a new dangling edge"
    // are pulled in -- and "neither ordering" contains the substring
    // "either order", which false-positives the assertion below.
    let agents_after_heading = agents
        .split("### Lock Acquisition Order")
        .nth(1)
        .expect("AGENTS.md should include a lock acquisition order section");
    let agents_section_end = ["\n## ", "\n### "]
        .iter()
        .filter_map(|marker| agents_after_heading.find(marker))
        .min()
        .unwrap_or(agents_after_heading.len());
    let agents_section = &agents_after_heading[..agents_section_end];
    let write_apply_section = write_apply
        .split("//! # Lock Acquisition Order")
        .nth(1)
        .expect("write apply module should include a lock acquisition order comment");
    let db_mod_section = db_mod
        .split("// Lock ordering for write-path primitives:")
        .nth(1)
        .expect("db module should include a lock acquisition order comment");

    for (name, section) in [
        ("AGENTS.md", agents_section),
        ("write apply module", write_apply_section),
        ("db module", db_mod_section),
    ] {
        assert!(
            !section.contains("outgoing/incoming"),
            "{name} should document `outgoing` and `incoming` as separate ordered entries"
        );
        assert!(
            !contains_whole_phrase(section, "either order"),
            "{name} should not allow outgoing and incoming adjacency indexes in either order"
        );
    }

    for (name, section) in [
        ("AGENTS.md", agents_section),
        ("write apply module", write_apply_section),
        ("db module", db_mod_section),
    ] {
        assert_eq!(
            extract_numbered_lock_order(section),
            expected_order,
            "{name} should document the lock acquisition order as a numbered list"
        );
    }
}

// ---------------------------------------------------------------------------
// Source-path references in living documentation (ADR-0071, Phase 0)
// ---------------------------------------------------------------------------

/// Markdown files that describe the code as it is now. Historical records
/// (`docs/adr/`, `docs/plans/`, `docs/specs/`, `docs/analysis/`,
/// `docs/design/`, `docs/spikes/`, ...) describe the code as it was when they
/// were written, so they are not checked.
fn living_docs(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut docs: Vec<std::path::PathBuf> = [
        "AGENTS.md",
        "README.md",
        "TESTING.md",
        "WORKTREE_WORKFLOW.md",
        "SECURITY.md",
    ]
    .iter()
    .map(|name| root.join(name))
    .filter(|path| path.is_file())
    .collect();
    collect_markdown(&root.join("docs"), false, &mut docs);
    for living_dir in ["guides", "architecture", "testing"] {
        collect_markdown(&root.join("docs").join(living_dir), true, &mut docs);
    }
    docs.sort();
    docs
}

fn collect_markdown(dir: &std::path::Path, recursive: bool, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if recursive {
                collect_markdown(&path, true, out);
            }
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
}

const fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')
}

/// Every `src/...rs` token in `text` that starts a path (the character before
/// it cannot be part of a path, so `crates/x/src/lib.rs` yields nothing here;
/// a crate-relative `src/lib.rs` is resolved against each member crate).
fn source_path_refs(text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    for (start, _) in text.match_indices("src/") {
        if text[..start].chars().next_back().is_some_and(is_path_char) {
            continue;
        }
        let token: String = text[start..]
            .chars()
            .take_while(|&c| is_path_char(c))
            .collect();
        let token = token.trim_end_matches(['.', '/', '-']);
        if std::path::Path::new(token)
            .extension()
            .is_some_and(|ext| ext == "rs")
        {
            refs.push(token.to_string());
        }
    }
    refs
}

/// A reference names a module, not a file layout: `src/a/b.rs` also resolves
/// when `src/a/b/mod.rs` exists, and the other way around. This keeps docs
/// valid across the `mod.rs` -> `foo.rs` move (ADR-0071, D1).
fn module_path_exists(base: &std::path::Path, rel: &str) -> bool {
    if base.join(rel).is_file() {
        return true;
    }
    let alternative = rel.strip_suffix("/mod.rs").map_or_else(
        || format!("{}/mod.rs", rel.trim_end_matches(".rs")),
        |module| format!("{module}.rs"),
    );
    base.join(alternative).is_file()
}

/// Roots a documented `src/...` path may be relative to: the repository root,
/// then each workspace member and side crate.
fn source_roots(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut roots = vec![root.to_path_buf(), root.join("python"), root.join("fuzz")];
    if let Ok(entries) = fs::read_dir(root.join("crates")) {
        let mut members: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        members.sort();
        roots.extend(members);
    }
    roots
}

#[test]
fn source_path_refs_skip_paths_inside_other_paths() {
    let text = "see `src/db/mod.rs`, crates/x/src/lib.rs and (src/core/id.rs).";
    assert_eq!(
        source_path_refs(text),
        vec!["src/db/mod.rs".to_string(), "src/core/id.rs".to_string()]
    );
}

#[test]
fn module_path_resolves_in_both_module_styles() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    // `src/db.rs` exists: both spellings resolve.
    assert!(module_path_exists(root, "src/db/mod.rs"));
    assert!(module_path_exists(root, "src/db.rs"));
    assert!(!module_path_exists(root, "src/no_such_module.rs"));
}

/// Living docs must not name a `src/` file that does not exist. A move that
/// leaves a dead reference fails here and must update the doc in the same PR.
#[test]
fn living_docs_reference_existing_source_paths() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = source_roots(root);
    let mut dead = Vec::new();
    for doc in living_docs(root) {
        let text = fs::read_to_string(&doc).expect("living doc is readable");
        for rel in source_path_refs(&text) {
            if !roots.iter().any(|base| module_path_exists(base, &rel)) {
                let shown = doc.strip_prefix(root).unwrap_or(&doc).display().to_string();
                dead.push(format!("{shown}: {rel}"));
            }
        }
    }
    dead.sort();
    dead.dedup();
    assert!(
        dead.is_empty(),
        "living docs reference source files that do not exist \
         (update the doc, or move a historical record under docs/adr|plans|specs):\n  {}",
        dead.join("\n  ")
    );
}

// ---------------------------------------------------------------------------
// Relative links and anchors in living documentation
// ---------------------------------------------------------------------------

/// Docs whose links must resolve: the living docs, the SDK READMEs, and the
/// changelog (its links are followed from the release page).
fn linked_docs(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut docs = living_docs(root);
    for extra in [
        "CHANGELOG.md",
        "python/README.md",
        "clients/typescript/README.md",
    ] {
        let path = root.join(extra);
        if path.is_file() {
            docs.push(path);
        }
    }
    docs.sort();
    docs
}

/// `text` with fenced code blocks and inline code spans blanked out, so a
/// link-shaped string inside an example is not checked.
fn strip_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            out.push('\n');
            continue;
        }
        if in_fence {
            out.push('\n');
            continue;
        }
        let mut in_span = false;
        for c in line.chars() {
            if c == '`' {
                in_span = !in_span;
            } else if !in_span {
                out.push(c);
            }
        }
        out.push('\n');
    }
    out
}

/// Every inline Markdown link target (`[text](target)`) in `text`, code
/// excluded. A target is cut at the first space, so `(a.md "title")` yields
/// `a.md`.
fn markdown_link_targets(text: &str) -> Vec<String> {
    let text = strip_code(text);
    let mut targets = Vec::new();
    for (start, _) in text.match_indices("](") {
        let target: String = text[start + 2..]
            .chars()
            .take_while(|&c| c != ')' && !c.is_whitespace())
            .collect();
        if !target.is_empty() {
            targets.push(target);
        }
    }
    targets
}

/// True for a target that leaves the repository (a URL, a mail address).
fn is_external(target: &str) -> bool {
    target.contains("://") || target.starts_with("mailto:")
}

/// The anchor GitHub gives a heading: lower case, punctuation other than
/// `-` and `_` dropped, spaces turned into `-`.
fn github_heading_slug(heading: &str) -> String {
    heading
        .trim()
        .to_lowercase()
        .chars()
        .filter(|&c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// Every anchor a Markdown document defines: one per heading (a repeated
/// heading gets `-1`, `-2`, ...), plus explicit `<a name>` / `<a id>` tags.
fn markdown_anchors(text: &str) -> std::collections::HashSet<String> {
    let mut anchors = std::collections::HashSet::new();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let hashes = line.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
            let slug = github_heading_slug(&line[hashes..].replace('`', ""));
            let count = seen.entry(slug.clone()).or_insert(0);
            anchors.insert(if *count == 0 {
                slug
            } else {
                format!("{slug}-{count}")
            });
            *count += 1;
        }
        for marker in ["<a name=\"", "<a id=\""] {
            for (start, _) in line.match_indices(marker) {
                let rest = &line[start + marker.len()..];
                if let Some(end) = rest.find('"') {
                    anchors.insert(rest[..end].to_string());
                }
            }
        }
    }
    anchors
}

#[test]
fn markdown_link_targets_skip_code_and_titles() {
    let text = "[a](b.md) `[x](y.md)` [c](d.md#e \"t\")\n```\n[f](g.md)\n```\n";
    assert_eq!(
        markdown_link_targets(text),
        vec!["b.md".to_string(), "d.md#e".to_string()]
    );
}

#[test]
fn github_heading_slug_matches_github() {
    assert_eq!(
        github_heading_slug(" Atomic multi-write batches (`apply_batch`)"),
        "atomic-multi-write-batches-apply_batch"
    );
    assert_eq!(github_heading_slug("Tracy Profiler"), "tracy-profiler");
    assert_eq!(
        github_heading_slug("⚠️ Pre-Commit: Checks"),
        "-pre-commit-checks"
    );
}

#[test]
fn markdown_anchors_number_repeated_headings() {
    let anchors =
        markdown_anchors("# Usage\n## Usage\n```\n# not a heading\n```\n<a id=\"x\"></a>\n");
    assert!(anchors.contains("usage"));
    assert!(anchors.contains("usage-1"));
    assert!(anchors.contains("x"));
    assert!(!anchors.contains("not-a-heading"));
}

/// A relative link in a living doc must name a file that exists, resolved
/// from the doc's own directory (as GitHub resolves it), and an anchor into a
/// Markdown file must name a heading that file has. A move or a retitled
/// heading that leaves a dead link fails here.
#[test]
fn living_docs_relative_links_resolve() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut dead = Vec::new();
    for doc in linked_docs(root) {
        let text = fs::read_to_string(&doc).expect("linked doc is readable");
        let dir = doc.parent().unwrap_or(root);
        let shown = doc.strip_prefix(root).unwrap_or(&doc).display().to_string();
        for target in markdown_link_targets(&text) {
            if is_external(&target) {
                continue;
            }
            let (path, anchor) = target.split_once('#').unwrap_or((&target, ""));
            let file = if path.is_empty() {
                doc.clone()
            } else {
                dir.join(path)
            };
            if !file.exists() {
                dead.push(format!("{shown}: {target} (no such file)"));
                continue;
            }
            if anchor.is_empty() || file.extension().is_none_or(|ext| ext != "md") {
                continue;
            }
            let linked = fs::read_to_string(&file).expect("linked Markdown file is readable");
            if !markdown_anchors(&linked).contains(anchor) {
                dead.push(format!("{shown}: {target} (no such heading)"));
            }
        }
    }
    dead.sort();
    dead.dedup();
    assert!(
        dead.is_empty(),
        "{} dead relative link(s) in living docs (links resolve from the doc's \
         own directory):\n  {}",
        dead.len(),
        dead.join("\n  ")
    );
}

// ---------------------------------------------------------------------------
// `just` recipes named in living documentation
// ---------------------------------------------------------------------------

/// Every recipe and alias the justfile defines. A recipe header is an
/// unindented `name params...:` line; `name := value` is a variable, and
/// `[attr]` lines and comments are skipped.
fn justfile_recipes(justfile: &str) -> std::collections::HashSet<String> {
    let mut recipes = std::collections::HashSet::new();
    for line in justfile.lines() {
        if let Some(rest) = line.strip_prefix("alias ") {
            if let Some((name, _)) = rest.split_once(":=") {
                recipes.insert(name.trim().to_string());
            }
            continue;
        }
        let header = line.strip_prefix('@').unwrap_or(line);
        let name: String = header
            .chars()
            .take_while(|&c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .collect();
        if name.is_empty() || !header.starts_with(|c: char| c.is_ascii_alphabetic()) {
            continue;
        }
        let rest = header[name.len()..].trim_start();
        if rest.starts_with(":=") {
            continue;
        }
        // Parameters (`scale='smoke'`, `TARGET="x"`) come before the colon;
        // a `:=` there would be a variable, not a recipe.
        if let Some(colon) = rest.find(':')
            && !rest[colon..].starts_with(":=")
        {
            recipes.insert(name);
        }
    }
    recipes
}

/// The recipe of every `just <recipe>` command in the code of `text`: a line
/// of a fenced block (an optional `$ ` prompt first), or an inline code span
/// that starts with `just `. Prose such as "just the newly-applied versions"
/// is not code, so it yields nothing.
fn just_recipe_refs(text: &str) -> Vec<String> {
    fn recipe_of(command: &str) -> Option<String> {
        let command = command.trim_start();
        let command = command.strip_prefix("$ ").unwrap_or(command);
        let rest = command.strip_prefix("just ")?;
        let name: String = rest
            .trim_start()
            .chars()
            .take_while(|&c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .collect();
        // `just --list` and friends are flags, not recipes.
        (!name.is_empty() && !name.starts_with('-')).then_some(name)
    }
    let mut refs = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            refs.extend(recipe_of(line));
            continue;
        }
        for (i, span) in line.split('`').enumerate() {
            if i % 2 == 1 {
                refs.extend(recipe_of(span));
            }
        }
    }
    refs
}

#[test]
fn justfile_recipes_reads_headers_with_parameters() {
    let justfile = "set shell := [\"bash\"]\nroot := \"x\"\n# comment\n\
                    default:\n    @just --list\n[private]\n@quiet:\n    true\n\
                    fuzz TARGET=\"wal\" TIME=\"60\":\n    cargo fuzz\n\
                    bench scale='smoke' enforce='0':\n    true\nalias t := test\n";
    let recipes = justfile_recipes(justfile);
    for name in ["default", "quiet", "fuzz", "bench", "t"] {
        assert!(recipes.contains(name), "{name} is a recipe");
    }
    for name in ["set", "root", "private"] {
        assert!(!recipes.contains(name), "{name} is not a recipe");
    }
}

#[test]
fn just_recipe_refs_read_code_not_prose() {
    let text = "Run `just test` and `just --list`, rebuild just the index.\n\
                ```bash\njust lint   # comment\n$ just fuzz wal_replay\ncargo test\n```\n\
                | `just fuzz-smoke` | table |\n";
    assert_eq!(
        just_recipe_refs(text),
        vec!["test", "lint", "fuzz", "fuzz-smoke"]
    );
}

/// A `just <recipe>` command in a living doc must name a recipe the root
/// justfile defines. A renamed or removed recipe that a doc still tells the
/// reader to run fails here.
#[test]
fn living_docs_name_existing_just_recipes() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let justfile = fs::read_to_string(root.join("justfile")).expect("justfile is readable");
    let recipes = justfile_recipes(&justfile);
    let mut missing = Vec::new();
    for doc in linked_docs(root) {
        let text = fs::read_to_string(&doc).expect("linked doc is readable");
        let shown = doc.strip_prefix(root).unwrap_or(&doc).display().to_string();
        for recipe in just_recipe_refs(&text) {
            if !recipes.contains(&recipe) {
                missing.push(format!("{shown}: just {recipe}"));
            }
        }
    }
    missing.sort();
    missing.dedup();
    assert!(
        missing.is_empty(),
        "{} `just` command(s) in living docs name no recipe in the justfile:\n  {}",
        missing.len(),
        missing.join("\n  ")
    );
}

// ---------------------------------------------------------------------------
// API names in the Rust examples of living documentation
// ---------------------------------------------------------------------------

/// API names that the Rust examples of a doc use and the code does not define
/// (a few come from other crates), as distinct names per doc, measured at
/// trunk `423847c` (2026-12-28). The number only goes down: fix the examples,
/// then lower or delete the entry. Never add a doc or raise a number.
const UNKNOWN_API_BUDGET: &[(&str, usize)] = &[
    ("docs/ARCHITECTURE.md", 3),
    ("docs/BENCHMARKING.md", 2),
    ("docs/CODING_STANDARDS.md", 7),
    ("docs/DEDUPLICATION_POLICY.md", 1),
    ("docs/DEVELOPMENT_WORKFLOW.md", 1),
    ("docs/MVCC_SNAPSHOT_DESIGN.md", 2),
    ("docs/OBSERVABILITY_PHASE5.md", 6),
    ("docs/VECTOR_SEARCH_DESIGN.md", 3),
    ("docs/architecture/durability-modes.md", 2),
    ("docs/guides/hybrid-query-guide.md", 5),
    ("docs/guides/index-persistence-guide.md", 19),
    ("docs/guides/query-pipeline-guide.md", 3),
    ("docs/guides/sharding-guide.md", 17),
    ("docs/query-language-design.md", 5),
    ("docs/vector-index-format.md", 11),
];

/// The Rust code of `text`: every line of a fence that opens with
/// `` ```rust ``, with its 1-based line number, code only.
fn rust_example_lines(text: &str) -> Vec<(usize, String)> {
    let mut lines = Vec::new();
    let mut fence: Option<bool> = None;
    for (index, line) in text.lines().enumerate() {
        if let Some(info) = line.trim_start().strip_prefix("```") {
            fence = match fence {
                Some(_) => None,
                None => Some(info.starts_with("rust")),
            };
        } else if fence == Some(true) {
            lines.push((index + 1, code_only(line)));
        }
    }
    lines
}

/// `line` with its `//` comment and the contents of its string literals cut
/// out: `f("MyLabel") // x` gives `f("")`.
fn code_only(line: &str) -> String {
    let mut code = String::with_capacity(line.len());
    let mut in_string = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if in_string => {
                chars.next();
            }
            '"' => {
                in_string = !in_string;
                code.push(c);
            }
            '/' if !in_string && chars.peek() == Some(&'/') => break,
            _ if in_string => {}
            _ => code.push(c),
        }
    }
    code
}

/// Every identifier in `code`, with the byte offset where it starts.
fn identifiers(code: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    let mut start = None;
    for (at, c) in code.char_indices().chain([(code.len(), ' ')]) {
        match (c.is_ascii_alphanumeric() || c == '_', start) {
            (true, None) => start = Some(at),
            (false, Some(from)) => {
                if !code[from..].starts_with(|c: char| c.is_ascii_digit()) {
                    found.push((from, &code[from..at]));
                }
                start = None;
            }
            _ => {}
        }
    }
    found
}

/// `HnswConfig` or `NodeId`: two or more capitalized parts. A one-part name
/// such as `Session` can be an English word, so it is not checked.
fn is_compound_type_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
        && !name.contains('_')
        && name
            .as_bytes()
            .windows(2)
            .any(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase())
}

/// One API name that a line of example code uses.
#[derive(Debug, PartialEq, Eq)]
enum ApiRef<'a> {
    /// `db.name(`: a method on the database handle.
    DbMethod(&'a str),
    /// `.name(`, `::name(`, or a compound type name.
    Name(&'a str),
}

fn api_refs(code: &str) -> Vec<ApiRef<'_>> {
    let mut refs = Vec::new();
    let mut previous: Option<(usize, &str)> = None;
    for (start, name) in identifiers(code) {
        let before = &code[..start];
        let is_call = code[start + name.len()..].starts_with('(');
        let on_db = before.ends_with('.')
            && previous.is_some_and(|(at, word)| word == "db" && at + 3 == start);
        if is_call && on_db {
            refs.push(ApiRef::DbMethod(name));
        } else if (is_call && (before.ends_with('.') || before.ends_with("::")))
            || is_compound_type_name(name)
        {
            refs.push(ApiRef::Name(name));
        }
        previous = Some((start, name));
    }
    refs
}

/// Names that a `fn`, `struct`, `enum`, `trait`, or `type` item in `code`
/// defines.
fn defined_names<'a>(code: &'a str, keywords: &[&str]) -> Vec<&'a str> {
    let words = identifiers(code);
    words
        .windows(2)
        .filter(|pair| keywords.contains(&pair[0].1))
        .map(|pair| pair[1].1)
        .collect()
}

fn collect_rust_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if name != "target" && name != "tests" {
                collect_rust_sources(&path, out);
            }
        } else if name.ends_with(".rs") && !name.ends_with("tests.rs") {
            out.push(path);
        }
    }
}

/// What the code defines: every identifier outside comments, and every
/// function in a file that implements `AletheiaDB`.
struct KnownApi {
    names: std::collections::HashSet<String>,
    db_methods: std::collections::HashSet<String>,
}

impl KnownApi {
    fn read(root: &std::path::Path) -> Self {
        let mut files = Vec::new();
        for dir in ["src", "crates", "python/src", "examples", "benches"] {
            collect_rust_sources(&root.join(dir), &mut files);
        }
        let mut names = std::collections::HashSet::new();
        // `db` can be an `Arc<AletheiaDB>`.
        let mut db_methods = std::collections::HashSet::from(["clone".to_string()]);
        for file in files {
            let text = fs::read_to_string(&file).expect("source file is readable");
            let implements_db =
                text.contains("impl AletheiaDB {") || text.contains(" for AletheiaDB {");
            for line in text.lines() {
                let code = &code_only(line);
                names.extend(identifiers(code).into_iter().map(|(_, n)| n.to_string()));
                if implements_db {
                    db_methods.extend(defined_names(code, &["fn"]).into_iter().map(str::to_string));
                }
            }
        }
        Self { names, db_methods }
    }

    /// The distinct API names that the Rust examples of `text` use and neither
    /// the code nor an example of `text` defines, each with its first line.
    fn unknown_in(&self, text: &str) -> std::collections::BTreeMap<String, usize> {
        let lines = rust_example_lines(text);
        let local: std::collections::HashSet<&str> = lines
            .iter()
            .flat_map(|(_, code)| defined_names(code, &["fn", "struct", "enum", "trait", "type"]))
            .collect();
        let mut unknown = std::collections::BTreeMap::new();
        for (number, code) in &lines {
            for api in api_refs(code) {
                let (name, known) = match api {
                    ApiRef::DbMethod(name) => (name, self.db_methods.contains(name)),
                    ApiRef::Name(name) => (name, self.names.contains(name)),
                };
                if !known && !local.contains(name) {
                    unknown.entry(name.to_string()).or_insert(*number);
                }
            }
        }
        unknown
    }
}

#[test]
fn api_refs_read_calls_and_compound_types() {
    assert_eq!(
        api_refs("let r = db.find_similar(HnswConfig::new(4), id)?.len();"),
        vec![
            ApiRef::DbMethod("find_similar"),
            ApiRef::Name("HnswConfig"),
            ApiRef::Name("new"),
            ApiRef::Name("len"),
        ]
    );
    // A field, a free function, and a one-part type are not checked.
    assert_eq!(api_refs("node.label; validate(Session)"), vec![]);
    // Only the handle itself is the database.
    assert_eq!(api_refs("other_db.open()"), vec![ApiRef::Name("open")]);
}

#[test]
fn unknown_api_names_skip_prose_comments_and_local_items() {
    let api = KnownApi {
        names: ["new".to_string(), "add".to_string()].into(),
        db_methods: ["write".to_string()].into(),
    };
    let text = "`gone()` in prose\n```text\nx.gone()\n```\n\
                ```rust\nstruct MyThing;\nMyThing::new(); // x.gone()\ndb.write(\"MyLabel // x\");\n\
                db.add();\nx.add();\nx.missing();\n```\n";
    // `add` exists somewhere, but not on the database.
    assert_eq!(
        api.unknown_in(text),
        std::collections::BTreeMap::from([("add".to_string(), 9), ("missing".to_string(), 11)])
    );
}

/// A Rust example in a living doc must not call an API that does not exist.
/// A renamed or removed method that a guide still teaches fails here.
#[test]
fn living_docs_rust_examples_name_existing_apis() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let api = KnownApi::read(root);
    let mut budgets: std::collections::BTreeMap<&str, usize> =
        UNKNOWN_API_BUDGET.iter().copied().collect();
    let mut problems = Vec::new();
    for doc in linked_docs(root) {
        let text = fs::read_to_string(&doc).expect("linked doc is readable");
        let shown = doc
            .strip_prefix(root)
            .unwrap_or(&doc)
            .to_string_lossy()
            .replace('\\', "/");
        let unknown = api.unknown_in(&text);
        let budget = budgets.remove(shown.as_str()).unwrap_or(0);
        if unknown.len() > budget {
            problems.push(format!(
                "{shown}: {} unknown API name(s), budget {budget}",
                unknown.len()
            ));
            for (name, line) in unknown {
                problems.push(format!("    line {line}: {name}"));
            }
        } else if unknown.len() < budget {
            problems.push(format!(
                "{shown}: {} unknown API name(s), budget {budget}: lower UNKNOWN_API_BUDGET",
                unknown.len()
            ));
        }
    }
    for doc in budgets.keys() {
        problems.push(format!(
            "{doc}: no such living doc: delete it from UNKNOWN_API_BUDGET"
        ));
    }
    assert!(
        problems.is_empty(),
        "Rust examples in living docs name APIs that the code does not define:\n  {}",
        problems.join("\n  ")
    );
}

/// The `AletheiaDB` constructors in `code` whose `Result` is used as if it
/// were the database: the call is the whole initializer (`= ...;`) or the
/// whole argument (`Arc::new(...)`), with no `?`, `unwrap`, or `expect`.
fn unhandled_constructors(code: &str) -> Vec<&str> {
    let mut found = Vec::new();
    for (start, prefix) in code.match_indices("AletheiaDB::") {
        let name_at = start + prefix.len();
        let name_len = code[name_at..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(code.len() - name_at);
        let name = &code[name_at..name_at + name_len];
        if name != "new" && name != "open" && !name.starts_with("with_") {
            continue;
        }
        let mut depth = 0_usize;
        for (at, c) in code[name_at + name_len..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' if depth > 1 => depth -= 1,
                ')' => {
                    let rest = &code[name_at + name_len + at + 1..];
                    if rest.starts_with([';', ')']) {
                        found.push(name);
                    }
                    break;
                }
                _ if depth == 0 => break,
                _ => {}
            }
        }
    }
    found
}

#[test]
fn unhandled_constructors_need_a_question_mark_or_unwrap() {
    assert_eq!(
        unhandled_constructors("let db = AletheiaDB::new();"),
        ["new"]
    );
    assert_eq!(
        unhandled_constructors("let db = Arc::new(AletheiaDB::with_config(wal(1)));"),
        ["with_config"]
    );
    for handled in [
        "let db = AletheiaDB::new()?;",
        "let db = Arc::new(AletheiaDB::open(path)?);",
        "let db = AletheiaDB::new().unwrap();",
        "match AletheiaDB::open(path) {",
    ] {
        assert!(unhandled_constructors(handled).is_empty(), "{handled}");
    }
}

/// Every `AletheiaDB` constructor returns a `Result`. An example that skips
/// it does not compile, and it is the first line that a reader copies.
#[test]
fn living_docs_rust_examples_handle_the_constructor_result() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut unhandled = Vec::new();
    for doc in linked_docs(root) {
        let text = fs::read_to_string(&doc).expect("linked doc is readable");
        let shown = doc.strip_prefix(root).unwrap_or(&doc).display().to_string();
        for (number, code) in rust_example_lines(&text) {
            for name in unhandled_constructors(&code) {
                unhandled.push(format!("{shown}:{number}: AletheiaDB::{name}"));
            }
        }
    }
    assert!(
        unhandled.is_empty(),
        "{} Rust example(s) in living docs use a constructor's `Result` as the \
         database (add `?`):\n  {}",
        unhandled.len(),
        unhandled.join("\n  ")
    );
}
