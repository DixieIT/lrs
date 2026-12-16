//! contracts.inspect: binding snapshot of the public Rust surface.
//!
//! Walks each contract crate from lib.rs through `mod` decls, keeps pub items
//! only, empties bodies, and writes the result below the marker line.

use std::mem;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use syn::punctuated::Punctuated;
use syn::{Attribute, Field, Fields, File, ImplItem, Item, ItemImpl, Meta, TraitItem, Visibility};

const FILE: &str = "contracts.inspect";
const MARKER: &str = ";; ==== BEGIN GENERATED: cargo xtask inspect (do not edit below) ====";
const KEEP_ATTRS: [&str; 4] = ["derive", "serde", "non_exhaustive", "repr"];
const CRATES: [(&str, &str); 3] = [
    ("protocol", "crates/contracts/protocol/src"),
    ("sdk", "crates/contracts/sdk/src"),
    ("runtime", "crates/runtime/src"),
];

pub fn run(root: &Path, check: bool) -> Result<()> {
    let path = root.join(FILE);
    let existing = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let expected = merge(&existing, &snapshot(root)?);
    if expected == existing {
        println!("contracts.inspect {}", if check { "ok" } else { "up to date" });
        return Ok(());
    }
    if !check {
        std::fs::write(&path, &expected).with_context(|| format!("write {}", path.display()))?;
        println!("contracts.inspect updated");
        return Ok(());
    }
    for (n, old, new) in diff(&existing, &expected).into_iter().take(20) {
        println!("line {n}: - {old}");
        println!("line {n}: + {new}");
    }
    bail!("contracts.inspect is stale: run `cargo xtask inspect`")
}

// Generated text for every contract crate, deterministic, no timestamps.
fn snapshot(root: &Path) -> Result<String> {
    let mut blocks = vec![format!("// ===== edges (enforced by cargo xtask arch) =====\n\n{}", crate::arch::rules_text())];
    for (name, dir) in CRATES {
        blocks.push(format!("// ===== crate {name} ({dir}) =====\n"));
        for (rel, file) in collect(&root.join(dir))? {
            blocks.push(format!("// --- {rel}\n\n{}\n", prettyplease::unparse(&file).trim_end()));
        }
    }
    Ok(blocks.join("\n"))
}

// Everything on disk through the marker line, blank line, then generated.
fn merge(existing: &str, generated: &str) -> String {
    let head = match existing.lines().position(|l| l == MARKER) {
        Some(i) => existing.lines().take(i + 1).map(|l| format!("{l}\n")).collect::<String>(),
        None => format!("{existing}\n{MARKER}\n"),
    };
    format!("{head}\n{generated}")
}

// (1-based line, old, new) for every differing line.
fn diff<'a>(old: &'a str, new: &'a str) -> Vec<(usize, &'a str, &'a str)> {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    (0..a.len().max(b.len()))
        .filter(|&i| a.get(i) != b.get(i))
        .map(|i| (i + 1, a.get(i).copied().unwrap_or(""), b.get(i).copied().unwrap_or("")))
        .collect()
}

// Filtered files of one crate, lib.rs first, then mod decls in order (DFS).
fn collect(src: &Path) -> Result<Vec<(String, File)>> {
    let mut out = Vec::new();
    walk(src, &src.join("lib.rs"), src, &mut out)?;
    Ok(out)
}

fn walk(src: &Path, file: &Path, mod_dir: &Path, out: &mut Vec<(String, File)>) -> Result<()> {
    let text = std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    let ast = syn::parse_file(&text).with_context(|| format!("parse {}", file.display()))?;
    let children = child_mods(&ast.items, mod_dir)?;
    let kept = filter_file(ast);
    if !kept.items.is_empty() {
        let rel = file.strip_prefix(src).with_context(|| format!("strip {}", file.display()))?;
        out.push((rel.to_string_lossy().into_owned(), kept));
    }
    for (f, d) in children {
        walk(src, &f, &d, out)?;
    }
    Ok(())
}

// (file, module dir) of every non-test `mod x;`, inline modules included.
fn child_mods(items: &[Item], dir: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let mut out = Vec::new();
    for item in items {
        let Item::Mod(m) = item else { continue };
        if is_test(&m.attrs) {
            continue;
        }
        let name = m.ident.to_string();
        match &m.content {
            Some((_, inner)) => out.extend(child_mods(inner, &dir.join(&name))?),
            None => out.push(resolve_mod(dir, &name)?),
        }
    }
    Ok(out)
}

fn resolve_mod(dir: &Path, name: &str) -> Result<(PathBuf, PathBuf)> {
    let flat = dir.join(format!("{name}.rs"));
    let nested = dir.join(name).join("mod.rs");
    let file = if flat.is_file() {
        flat
    } else if nested.is_file() {
        nested
    } else {
        bail!("mod {name}: neither {} nor {} exists", flat.display(), nested.display())
    };
    Ok((file, dir.join(name)))
}

fn is_test(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| matches!(&a.meta, Meta::List(l) if l.path.is_ident("cfg") && l.tokens.to_string() == "test"))
}

fn is_pub(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
}

fn keep_attrs(attrs: &mut Vec<Attribute>) {
    attrs.retain(|a| KEEP_ATTRS.iter().any(|k| a.path().is_ident(k)));
}

fn filter_file(mut file: File) -> File {
    file.shebang = None;
    file.frontmatter = None;
    keep_attrs(&mut file.attrs);
    file.items = filter_items(mem::take(&mut file.items));
    file
}

fn filter_items(items: Vec<Item>) -> Vec<Item> {
    items.into_iter().filter_map(filter_item).collect()
}

// Attrs of every item kind; None for verbatim/unknown kinds, which are dropped.
fn item_attrs(item: &mut Item) -> Option<&mut Vec<Attribute>> {
    Some(match item {
        Item::Const(i) => &mut i.attrs,
        Item::Enum(i) => &mut i.attrs,
        Item::ExternCrate(i) => &mut i.attrs,
        Item::Fn(i) => &mut i.attrs,
        Item::ForeignMod(i) => &mut i.attrs,
        Item::Impl(i) => &mut i.attrs,
        Item::Macro(i) => &mut i.attrs,
        Item::Mod(i) => &mut i.attrs,
        Item::Static(i) => &mut i.attrs,
        Item::Struct(i) => &mut i.attrs,
        Item::Trait(i) => &mut i.attrs,
        Item::TraitAlias(i) => &mut i.attrs,
        Item::Type(i) => &mut i.attrs,
        Item::Union(i) => &mut i.attrs,
        Item::Use(i) => &mut i.attrs,
        _ => return None,
    })
}

fn filter_item(mut item: Item) -> Option<Item> {
    let attrs = item_attrs(&mut item)?;
    if is_test(attrs) {
        return None;
    }
    keep_attrs(attrs);
    Some(match item {
        Item::Const(c) if is_pub(&c.vis) => Item::Const(c),
        Item::Static(s) if is_pub(&s.vis) => Item::Static(s),
        Item::Type(t) if is_pub(&t.vis) => Item::Type(t),
        Item::TraitAlias(t) if is_pub(&t.vis) => Item::TraitAlias(t),
        Item::Use(u) if is_pub(&u.vis) => Item::Use(u),
        Item::Enum(mut e) if is_pub(&e.vis) => {
            for v in e.variants.iter_mut() {
                keep_attrs(&mut v.attrs);
                strip_fields(&mut v.fields, false);
            }
            Item::Enum(e)
        }
        Item::Struct(mut s) if is_pub(&s.vis) => {
            strip_fields(&mut s.fields, true);
            Item::Struct(s)
        }
        Item::Union(mut u) if is_pub(&u.vis) => {
            keep_fields(&mut u.fields.named, true);
            Item::Union(u)
        }
        Item::Fn(mut f) if is_pub(&f.vis) => {
            f.block.stmts.clear();
            Item::Fn(f)
        }
        Item::Trait(mut t) if is_pub(&t.vis) => {
            filter_trait_items(&mut t.items);
            Item::Trait(t)
        }
        Item::Mod(mut m) if is_pub(&m.vis) => {
            if let Some((_, inner)) = &mut m.content {
                *inner = filter_items(mem::take(inner));
            }
            Item::Mod(m)
        }
        Item::Impl(mut i) => {
            if !filter_impl(&mut i) {
                return None;
            }
            Item::Impl(i)
        }
        _ => return None,
    })
}

// Struct/variant fields: optionally only pub ones, attrs stripped.
fn strip_fields(fields: &mut Fields, only_pub: bool) {
    match fields {
        Fields::Named(n) => keep_fields(&mut n.named, only_pub),
        Fields::Unnamed(u) => keep_fields(&mut u.unnamed, only_pub),
        Fields::Unit => {}
    }
}

fn keep_fields(fields: &mut Punctuated<Field, syn::Token![,]>, only_pub: bool) {
    *fields = mem::take(fields)
        .into_iter()
        .filter(|f| !only_pub || is_pub(&f.vis))
        .map(|mut f| {
            keep_attrs(&mut f.attrs);
            f
        })
        .collect();
}

// Trait items all kept (cfg(test) dropped), default bodies emptied.
fn filter_trait_items(items: &mut Vec<TraitItem>) {
    items.retain(|ti| match ti {
        TraitItem::Fn(f) => !is_test(&f.attrs),
        TraitItem::Const(c) => !is_test(&c.attrs),
        TraitItem::Type(t) => !is_test(&t.attrs),
        _ => false,
    });
    for ti in items.iter_mut() {
        match ti {
            TraitItem::Fn(f) => {
                keep_attrs(&mut f.attrs);
                if let Some(b) = &mut f.default {
                    b.stmts.clear();
                }
            }
            TraitItem::Const(c) => keep_attrs(&mut c.attrs),
            TraitItem::Type(t) => keep_attrs(&mut t.attrs),
            _ => {}
        }
    }
}

// Trait impls: kept with items removed. Inherent impls: pub fns/consts with
// emptied bodies. Returns false when an inherent impl has nothing left.
fn filter_impl(imp: &mut ItemImpl) -> bool {
    if imp.trait_.is_some() {
        imp.items.clear();
        return true;
    }
    imp.items = mem::take(&mut imp.items)
        .into_iter()
        .filter_map(|ii| match ii {
            ImplItem::Fn(mut f) if is_pub(&f.vis) && !is_test(&f.attrs) => {
                keep_attrs(&mut f.attrs);
                f.block.stmts.clear();
                Some(ImplItem::Fn(f))
            }
            ImplItem::Const(mut c) if is_pub(&c.vis) && !is_test(&c.attrs) => {
                keep_attrs(&mut c.attrs);
                Some(ImplItem::Const(c))
            }
            _ => None,
        })
        .collect();
    !imp.items.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_keeps_public_surface() {
        let src = r#"
/// doc
#[derive(Debug)]
pub struct S { pub a: u8, b: u8 }
pub fn f() -> u8 { 1 }
fn private() {}
#[cfg(test)]
mod t {}
impl S { pub fn shown(&self) -> u8 { 2 } fn hidden(&self) {} }
impl std::fmt::Display for S { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) } }
"#;
        let out = prettyplease::unparse(&filter_file(syn::parse_file(src).unwrap()));
        assert!(out.contains("#[derive(Debug)]"));
        assert!(out.contains("pub a: u8"));
        assert!(!out.contains("b: u8"));
        assert!(out.contains("pub fn f() -> u8 {}"));
        assert!(!out.contains("private"));
        assert!(!out.contains("mod t"));
        assert!(out.contains("pub fn shown(&self) -> u8 {}"));
        assert!(!out.contains("hidden"));
        assert!(out.contains("impl std::fmt::Display for S {}"));
        assert!(!out.contains("fmt(&self"));
        assert!(!out.contains("doc"));
    }

    #[test]
    fn merge_with_and_without_marker() {
        let generated = "fn x() {}\n";
        let with = format!("a\n{MARKER}\nold\n");
        assert_eq!(merge(&with, generated), format!("a\n{MARKER}\n\n{generated}"));
        let without = "a\n";
        assert_eq!(merge(without, generated), format!("a\n\n{MARKER}\n\n{generated}"));
        assert_eq!(merge(&merge(without, generated), generated), merge(without, generated));
    }
}
