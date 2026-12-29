//! Source details for library and binary targets, without expanding macros.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};
use codetwin_ir::{Module, Package, PackageId, Symbol, SymbolKind, Visibility};
use tree_sitter::{Node, Parser};

use super::relative_path;

pub(super) fn modules(package: &Package, root: &Path) -> Result<Vec<Module>> {
    let mut parser = Parser::new();
    parser.set_language(tree_sitter_rust::language())?;
    let mut scan = Scan {
        root,
        package: &package.id,
        parser,
        ancestors: BTreeSet::new(),
        modules: Vec::new(),
    };
    for target in &package.targets {
        let Some(kind) = target.kinds.iter().find(|kind| {
            matches!(
                kind.as_str(),
                "bin" | "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
            )
        }) else {
            continue;
        };
        let path = root.join(&target.source_path);
        let dir = path.parent().context("target has no source directory")?;
        scan.file(&format!("{kind} {}", target.name), &target.source_path, dir)?;
    }
    scan.modules
        .sort_by(|a, b| a.name.split("::").cmp(b.name.split("::")));
    Ok(scan.modules)
}

struct Scan<'a> {
    root: &'a Path,
    package: &'a PackageId,
    parser: Parser,
    ancestors: BTreeSet<String>,
    modules: Vec<Module>,
}

impl Scan<'_> {
    fn file(&mut self, name: &str, path: &str, dir: &Path) -> Result<()> {
        // Callers have already confined `path` to the workspace. A file that
        // cannot be read as UTF-8 stays in the tree so its siblings survive.
        let Ok(source) = std::fs::read_to_string(self.root.join(path)) else {
            self.modules.push(Module {
                id: format!("{}#{name}", self.package.0).into(),
                package: Some(self.package.clone()),
                name: name.into(),
                path: path.into(),
                symbols: Vec::new(),
                warnings: vec!["Unreadable source — declarations unavailable".into()],
                doc: None,
            });
            return Ok(());
        };
        let tree = self
            .parser
            .parse(&source, None)
            .context("Rust parse cancelled")?;
        self.ancestors.insert(path.into());
        self.items(name, Path::new(path), dir, &source, tree.root_node())?;
        self.ancestors.remove(path);
        Ok(())
    }

    fn items(
        &mut self,
        name: &str,
        path: &Path,
        dir: &Path,
        source: &str,
        body: Node<'_>,
    ) -> Result<()> {
        let mut module = Module {
            id: format!("{}#{name}", self.package.0).into(),
            package: Some(self.package.clone()),
            name: name.into(),
            path: path.into(),
            symbols: Vec::new(),
            warnings: Vec::new(),
            doc: None,
        };
        if body.has_error() {
            module
                .warnings
                .push("Partial parse — some declarations may be missing".into());
        }
        let mut children = BTreeMap::new();
        for item in body.named_children(&mut body.walk()) {
            let Some(symbol) = symbol(item, source) else {
                continue;
            };
            if symbol.kind == SymbolKind::Module {
                // Mutually exclusive cfg branches can declare the same module.
                children
                    .entry(symbol.name.clone())
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(item));
            }
            module.symbols.push(symbol);
        }
        for (ident, item) in children {
            if let Some(item) = item {
                self.child(&mut module, dir, source, item, &ident)?;
            } else {
                module
                    .warnings
                    .push(format!("Multiple declarations for {ident}"));
            }
        }
        self.modules.push(module);
        Ok(())
    }

    fn child(
        &mut self,
        parent: &mut Module,
        dir: &Path,
        source: &str,
        item: Node<'_>,
        ident: &str,
    ) -> Result<()> {
        let name = format!("{}::{ident}", parent.name);
        // A direct #[path] is relative to the containing file. Inside
        // an inline module it uses the inline module's directory.
        let Ok(attribute) = path_attribute(item, source) else {
            parent.warnings.push(format!("Unresolved path for {ident}"));
            return Ok(());
        };
        let explicit = attribute.map(|value| {
            if item.parent().is_some_and(|p| p.kind() == "source_file") {
                self.root.join(&parent.path).with_file_name(value)
            } else {
                dir.join(value)
            }
        });
        let child_dir = dir.join(ident.trim_start_matches("r#"));
        if let Some(inline) = item.child_by_field_name("body") {
            return self.items(
                &name,
                &parent.path,
                explicit.as_deref().unwrap_or(&child_dir),
                source,
                inline,
            );
        }

        let (file, next_dir) = if let Some(file) = explicit {
            let next = file.parent().context("module has no parent")?.to_owned();
            (file, next)
        } else {
            let flat = child_dir.with_extension("rs");
            let nested = child_dir.join("mod.rs");
            match (flat.is_file(), nested.is_file()) {
                (true, true) => {
                    parent
                        .warnings
                        .push(format!("Ambiguous source for {ident}"));
                    return Ok(());
                }
                (true, false) => (flat, child_dir),
                _ => (nested, child_dir),
            }
        };
        if !file.is_file() {
            parent.warnings.push(format!("Missing source for {ident}"));
            return Ok(());
        }
        let relative = relative_path(&file, self.root)?;
        if self.ancestors.contains(&relative) {
            parent.warnings.push(format!("Cycle at {ident}"));
            return Ok(());
        }
        self.file(&name, &relative, &next_dir)
    }
}

fn path_attribute<'a>(mut item: Node<'_>, source: &'a str) -> Result<Option<&'a str>, ()> {
    let mut path = None;
    while let Some(previous) = item.prev_named_sibling() {
        item = previous;
        match item.kind() {
            "line_comment" | "block_comment" => {}
            "attribute_item" => {
                let attr = item.named_child(0).ok_or(())?;
                match &source[attr.named_child(0).ok_or(())?.byte_range()] {
                    "cfg_attr" if source[attr.byte_range()].contains("path") => return Err(()),
                    "path" => {
                        let value = attr.child_by_field_name("value").ok_or(())?;
                        let literal = &source[value.byte_range()];
                        if path.is_some()
                            || !matches!(value.kind(), "string_literal" | "raw_string_literal")
                            || (value.kind() == "string_literal" && literal.contains('\\'))
                        {
                            return Err(());
                        }
                        let (_, rest) = literal.split_once('"').ok_or(())?;
                        path = Some(rest.rsplit_once('"').ok_or(())?.0);
                    }
                    _ => {}
                }
            }
            _ => break,
        }
    }
    Ok(path)
}

fn symbol(item: Node<'_>, source: &str) -> Option<Symbol> {
    let kind = match item.kind() {
        "mod_item" => SymbolKind::Module,
        "function_item" => SymbolKind::Function,
        "struct_item" => SymbolKind::Struct,
        "enum_item" => SymbolKind::Enum,
        "trait_item" => SymbolKind::Trait,
        "const_item" | "static_item" => SymbolKind::Constant,
        "type_item" => SymbolKind::TypeAlias,
        _ => return None,
    };
    let name = item.child_by_field_name("name")?;
    if name.is_missing() {
        return None;
    }
    let visibility = match item
        .named_child(0)
        .filter(|n| n.kind() == "visibility_modifier")
    {
        Some(node) if &source[node.byte_range()] == "pub" => Visibility::Public,
        Some(_) => Visibility::Internal,
        None => Visibility::Private,
    };
    Some(Symbol {
        name: source[name.byte_range()].into(),
        kind,
        visibility,
        line: u32::try_from(item.start_position().row + 1).ok()?,
        doc: None,
        signature: None,
    })
}
