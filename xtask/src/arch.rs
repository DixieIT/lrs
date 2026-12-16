//! Dependency-edge law over `cargo metadata --no-deps`. Every workspace crate
//! is classified by folder; every edge is checked against EDGE_RULES.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Class {
    Protocol,
    Sdk,
    Runtime,
    Core,
    Packages,
    Support,
    Frontend,
    Tool,
    Unclassified,
}

impl Class {
    fn is_package(self) -> bool {
        matches!(self, Class::Core | Class::Packages)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    pub name: String,
    pub class: Class,
    /// Workspace dependency names, all kinds (normal, dev, build), deduped.
    pub deps: Vec<String>,
}

struct Rule {
    id: &'static str,
    text: &'static str,
    /// True when an edge from -> to breaks the rule. A bad edge can break several rules.
    bad: fn(Class, Class) -> bool,
}

const EDGE_RULES: &[Rule] = &[
    Rule { id: "E1", text: "protocol -> (no workspace crate)", bad: |from, _| from == Class::Protocol },
    Rule { id: "E2", text: "sdk -> protocol only", bad: |from, to| from == Class::Sdk && to != Class::Protocol },
    Rule {
        id: "K",
        text: "runtime -> protocol, sdk only",
        bad: |from, to| from == Class::Runtime && !matches!(to, Class::Protocol | Class::Sdk),
    },
    Rule {
        id: "C1",
        text: "package -> not runtime, not frontend",
        bad: |from, to| from.is_package() && matches!(to, Class::Runtime | Class::Frontend),
    },
    Rule { id: "C2", text: "package -> not another package", bad: |from, to| from.is_package() && to.is_package() },
    Rule {
        id: "C",
        text: "package -> protocol, sdk, support only",
        // Catch-all: whatever C1/C2 do not already name.
        bad: |from, to| {
            from.is_package()
                && !matches!(to, Class::Protocol | Class::Sdk | Class::Support | Class::Runtime | Class::Frontend)
                && !to.is_package()
        },
    },
    Rule { id: "S1", text: "support -> (no workspace crate)", bad: |from, _| from == Class::Support },
    Rule { id: "F", text: "frontend -> not tool", bad: |from, to| from == Class::Frontend && to == Class::Tool },
    Rule {
        id: "X",
        text: "xtask -> (no workspace crate); nothing -> xtask",
        bad: |from, to| from == Class::Tool || to == Class::Tool,
    },
    Rule { id: "N", text: "nothing -> frontend", bad: |_, to| to == Class::Frontend },
];

/// File rules: checked on disk, not on edges.
const FILE_RULES: &[(&str, &str)] = &[
    (
        "C4",
        "package src/lib.rs has `impl FunctionPlugin for` or `impl PluginManifest for` -> plugin.toml has [[registrations]]",
    ),
    (
        "A",
        "no struct/enum outside contracts/protocol and contracts/sdk reuses a name those crates declare pub",
    ),
];

const PLUGIN_IMPLS: [&str; 4] = [
    "impl FunctionPlugin for",
    "impl PluginManifest for",
    "impl sdk::FunctionPlugin for",
    "impl sdk::PluginManifest for",
];

/// One line per rule: `<id> <text>`.
pub fn rules_text() -> String {
    let edges = EDGE_RULES.iter().map(|r| (r.id, r.text));
    let files = FILE_RULES.iter().copied();
    edges.chain(files).map(|(id, text)| format!("{id:<3} {text}\n")).collect()
}

/// Pure edge check. Each rule that matches an edge gets its own line.
pub fn violations(members: &[Member]) -> Vec<String> {
    let mut out = Vec::new();
    for m in members {
        if m.class == Class::Unclassified {
            out.push(format!("{}: unclassified crate (not under a known folder)", m.name));
        }
        for d in &m.deps {
            let Some(to) = members.iter().find(|x| x.name == *d) else { continue };
            for r in EDGE_RULES.iter().filter(|r| (r.bad)(m.class, to.class)) {
                out.push(format!("{} {} -> {}: {}", r.id, m.name, d, r.text));
            }
        }
    }
    out
}

pub fn run(root: &Path) -> anyhow::Result<()> {
    let root = root.canonicalize().with_context(|| format!("resolving {}", root.display()))?;
    let crates = load(&root)?;
    let members: Vec<Member> = crates.iter().map(|(m, _)| m.clone()).collect();
    let mut found = violations(&members);
    for (m, dir) in &crates {
        if m.class.is_package() {
            found.extend(plugin_violations(&m.name, dir)?);
        }
    }
    found.extend(redefinition_violations(&crates)?);
    if found.is_empty() {
        println!("architecture ok");
        return Ok(());
    }
    for v in &found {
        eprintln!("{v}");
    }
    bail!("{} architecture violation(s)", found.len())
}

/// Workspace members with their class and crate directory, sorted by name.
fn load(root: &Path) -> anyhow::Result<Vec<(Member, PathBuf)>> {
    let out = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(root)
        .output()
        .context("running cargo metadata")?;
    if !out.status.success() {
        bail!("cargo metadata failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).context("parsing cargo metadata")?;
    let pkgs = meta["packages"].as_array().context("cargo metadata: no packages array")?;

    let mut raw = Vec::new();
    for p in pkgs {
        let name = p["name"].as_str().context("package without name")?.to_string();
        let manifest = PathBuf::from(p["manifest_path"].as_str().context("package without manifest_path")?);
        let deps: Vec<String> = p["dependencies"]
            .as_array()
            .context("package without dependencies")?
            .iter()
            .filter_map(|d| d["name"].as_str())
            .map(str::to_string)
            .collect();
        raw.push((name, manifest, deps));
    }

    let names: Vec<String> = raw.iter().map(|(n, _, _)| n.clone()).collect();
    let mut crates = Vec::new();
    for (name, manifest, deps) in raw {
        let mut deps: Vec<String> = deps.into_iter().filter(|d| names.contains(d)).collect();
        deps.sort();
        deps.dedup();
        let dir = manifest.parent().context("manifest without parent dir")?.to_path_buf();
        let class = classify(root, &manifest);
        crates.push((Member { name, class, deps }, dir));
    }
    crates.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    Ok(crates)
}

fn classify(root: &Path, manifest: &Path) -> Class {
    let Some(dir) = manifest.parent() else { return Class::Unclassified };
    let Ok(rel) = dir.strip_prefix(root) else { return Class::Unclassified };
    let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
    match parts.as_slice() {
        ["crates", "contracts", "protocol"] => Class::Protocol,
        ["crates", "contracts", "sdk"] => Class::Sdk,
        ["crates", "runtime"] => Class::Runtime,
        ["crates", "core", _] => Class::Core,
        ["crates", "packages", _] => Class::Packages,
        ["crates", "support", _] => Class::Support,
        ["crates", "frontends", _] => Class::Frontend,
        ["xtask"] => Class::Tool,
        _ => Class::Unclassified,
    }
}

/// C4: a plugin package must declare its registrations in plugin.toml.
fn plugin_violations(name: &str, dir: &Path) -> anyhow::Result<Vec<String>> {
    let lib = dir.join("src/lib.rs");
    if !lib.is_file() {
        return Ok(Vec::new());
    }
    let src = std::fs::read_to_string(&lib).with_context(|| format!("reading {}", lib.display()))?;
    if !PLUGIN_IMPLS.iter().any(|p| src.contains(*p)) {
        return Ok(Vec::new());
    }
    let manifest = dir.join("plugin.toml");
    if !manifest.is_file() {
        return Ok(vec![format!("C4 {name}: has a plugin but no plugin.toml")]);
    }
    let text = std::fs::read_to_string(&manifest).with_context(|| format!("reading {}", manifest.display()))?;
    if text.contains("[[registrations]]") {
        Ok(Vec::new())
    } else {
        Ok(vec![format!("C4 {name}: plugin.toml has no [[registrations]]")])
    }
}

/// A: the public types of the contracts are defined once, there. Any other
/// workspace crate that declares a struct or enum of the same name is a
/// second definition of a contract type.
fn redefinition_violations(crates: &[(Member, PathBuf)]) -> anyhow::Result<Vec<String>> {
    let mut contract = BTreeSet::new();
    for (m, dir) in crates {
        if matches!(m.class, Class::Protocol | Class::Sdk) {
            for file in rust_files(&dir.join("src"))? {
                let src = read(&file)?;
                contract.extend(type_decls(&src).into_iter().filter(|d| d.is_pub).map(|d| d.name));
            }
        }
    }
    let mut out = Vec::new();
    for (m, dir) in crates {
        let elsewhere = !matches!(m.class, Class::Protocol | Class::Sdk | Class::Tool | Class::Unclassified);
        if !elsewhere {
            continue;
        }
        for file in rust_files(&dir.join("src"))? {
            let src = read(&file)?;
            let label = format!("{}: {}", m.name, file.display());
            out.extend(redefinitions(&contract, &label, &src));
        }
    }
    Ok(out)
}

/// One struct or enum declaration found by a line scan.
#[derive(Debug, PartialEq)]
struct TypeDecl {
    line: usize,
    name: String,
    is_pub: bool,
}

/// Every `struct X` / `enum X` declared at the start of a line, pub or not.
fn type_decls(src: &str) -> Vec<TypeDecl> {
    let mut out = Vec::new();
    for (i, line) in src.lines().enumerate() {
        let mut rest = line.trim_start();
        let mut is_pub = false;
        if let Some(after) = rest.strip_prefix("pub ") {
            is_pub = true;
            rest = after.trim_start();
        } else if rest.starts_with("pub(") {
            // `pub(crate)` and friends are not part of the contract surface.
            let Some(close) = rest.find(')') else { continue };
            rest = rest[close + 1..].trim_start();
        }
        let Some(after) = rest.strip_prefix("struct ").or_else(|| rest.strip_prefix("enum ")) else { continue };
        let name: String = after.trim_start().chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        if !name.is_empty() {
            out.push(TypeDecl { line: i + 1, name, is_pub });
        }
    }
    out
}

/// Violations for each declaration in `src` whose name is a contract type.
fn redefinitions(contract: &BTreeSet<String>, label: &str, src: &str) -> Vec<String> {
    type_decls(src)
        .into_iter()
        .filter(|d| contract.contains(&d.name))
        .map(|d| format!("A {label}:{} redefines contract type {}", d.line, d.name))
        .collect()
}

/// All `.rs` files under `dir`, recursively, sorted.
fn rust_files(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(d) = pending.pop() {
        for entry in std::fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))? {
            let path = entry.with_context(|| format!("listing {}", d.display()))?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

fn read(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(name: &str, class: Class, deps: &[&str]) -> Member {
        Member { name: name.into(), class, deps: deps.iter().map(|d| d.to_string()).collect() }
    }

    fn clean() -> Vec<Member> {
        vec![
            m("protocol", Class::Protocol, &[]),
            m("sdk", Class::Sdk, &["protocol"]),
            m("runtime", Class::Runtime, &["protocol", "sdk"]),
            m("tool-schema", Class::Support, &[]),
            m("scope", Class::Core, &["protocol", "sdk", "tool-schema"]),
            m("gateway", Class::Packages, &["protocol", "sdk"]),
            m("lrs", Class::Frontend, &["runtime", "scope", "gateway", "protocol", "sdk"]),
            m("xtask", Class::Tool, &[]),
        ]
    }

    /// Clean graph with one member's deps replaced.
    fn with_deps(name: &str, deps: &[&str]) -> Vec<Member> {
        clean()
            .into_iter()
            .map(|mem| if mem.name == name { m(&mem.name, mem.class, deps) } else { mem })
            .collect()
    }

    fn flagged(members: &[Member], id: &str) -> bool {
        violations(members).iter().any(|v| v.split_whitespace().next() == Some(id))
    }

    #[test]
    fn clean_graph_passes() {
        assert!(violations(&clean()).is_empty());
    }

    #[test]
    fn package_to_sibling_package_is_c2() {
        let g = with_deps("scope", &["protocol", "sdk", "gateway"]);
        assert!(flagged(&g, "C2"));
        assert!(!flagged(&g, "C"), "C1/C2 give the specific reason, C must not repeat it");
    }

    #[test]
    fn package_to_runtime_is_c1() {
        let g = with_deps("scope", &["protocol", "sdk", "runtime"]);
        assert!(flagged(&g, "C1"));
        assert!(!flagged(&g, "C"));
    }

    #[test]
    fn runtime_to_package_is_k() {
        let g = with_deps("runtime", &["protocol", "sdk", "scope"]);
        assert!(flagged(&g, "K"));
    }

    #[test]
    fn protocol_to_sdk_is_e1() {
        let g = with_deps("protocol", &["sdk"]);
        assert!(flagged(&g, "E1"));
    }

    #[test]
    fn anything_to_xtask_is_x() {
        let g = with_deps("gateway", &["protocol", "sdk", "xtask"]);
        assert!(flagged(&g, "X"));
    }

    fn contract(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_redefined_contract_type_is_flagged_pub_or_not() {
        let src = "pub struct Other;\npub(crate) enum Message {\n    A,\n}\nstruct Tool {\n}\n";
        let found = redefinitions(&contract(&["Message", "Tool"]), "lrs: x.rs", src);
        assert_eq!(found, vec![
            "A lrs: x.rs:2 redefines contract type Message".to_string(),
            "A lrs: x.rs:5 redefines contract type Tool".to_string(),
        ]);
    }

    #[test]
    fn a_type_with_a_new_name_or_a_use_is_not_a_redefinition() {
        let src = "use protocol::Message;\nlet s = \"struct Message\";\n// pub struct Message\npub struct Local;\n";
        assert!(redefinitions(&contract(&["Message"]), "ui: x.rs", src).is_empty());
    }

    #[test]
    fn contract_names_are_the_pub_declarations() {
        let decls = type_decls("pub struct A;\nstruct B;\npub enum C { X }\npub(crate) struct D;\n");
        let pub_names: Vec<&str> = decls.iter().filter(|d| d.is_pub).map(|d| d.name.as_str()).collect();
        assert_eq!(pub_names, vec!["A", "C"]);
        assert_eq!(decls.len(), 4, "pub(crate) is still a declaration, not a contract name");
    }

    #[test]
    fn rules_text_lists_every_rule() {
        let text = rules_text();
        for id in EDGE_RULES.iter().map(|r| r.id).chain(FILE_RULES.iter().map(|r| r.0)) {
            assert!(text.lines().any(|l| l.split_whitespace().next() == Some(id)), "{id} missing from rules_text");
        }
    }
}
