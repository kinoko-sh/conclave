use std::collections::{BTreeMap, BTreeSet};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, Declaration, ExportDefaultDeclarationKind, ImportDeclarationSpecifier,
    Statement,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

use crate::model::{ContentHash, SymbolKey, SymbolKind, SymbolVersion, Tree};

/// Returns true if `path` is a TypeScript / JavaScript module parsed at symbol granularity.
pub fn is_ts_js_module(path: &str) -> bool {
    let lc = path.to_ascii_lowercase();
    lc.ends_with(".ts")
        || lc.ends_with(".tsx")
        || lc.ends_with(".mts")
        || lc.ends_with(".cts")
        || lc.ends_with(".js")
        || lc.ends_with(".jsx")
        || lc.ends_with(".mjs")
        || lc.ends_with(".cjs")
}

/// Parse a TypeScript/JavaScript source file into ordered, top-level `SymbolVersion` units.
/// Each import binding becomes its own symbol so concurrent branches adding imports never conflict.
pub fn parse_ts_module(module: &str, source: &str) -> Result<Vec<SymbolVersion>, String> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(module).unwrap_or_else(|_| SourceType::ts());
    let ret = Parser::new(&allocator, source, source_type).parse();
    let errs: Vec<String> = ret.diagnostics.errors().map(|e| e.to_string()).collect();
    if !errs.is_empty() {
        return Err(format!("parse error in {module}: {}", errs.join("; ")));
    }

    let mut out = Vec::new();
    let mut order: u32 = 0;

    for stmt in &ret.program.body {
        let span = stmt.span();
        let raw_text = source
            .get(span.start as usize..span.end as usize)
            .unwrap_or("")
            .trim()
            .to_string();
        if raw_text.is_empty() {
            continue;
        }

        match stmt {
            Statement::ImportDeclaration(imp) => {
                let src = imp.source.value.as_str().unwrap_or_default().to_string();
                let is_type = imp.import_kind.is_type();
                let type_kw = if is_type { "type " } else { "" };
                if let Some(specs) = &imp.specifiers
                    && !specs.is_empty()
                {
                    for spec in specs {
                        let (local_name, text) = match spec {
                            ImportDeclarationSpecifier::ImportSpecifier(s) => {
                                let imported = s.imported.name().as_str();
                                let local = s.local.name.as_str();
                                let s_type = if !is_type && s.import_kind.is_type() {
                                    "type "
                                } else {
                                    ""
                                };
                                let binding = if imported == local {
                                    format!("{s_type}{local}")
                                } else {
                                    format!("{s_type}{imported} as {local}")
                                };
                                (
                                    format!("import:{src}:{local}"),
                                    format!("import {type_kw}{{ {binding} }} from \"{src}\";"),
                                )
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                                let local = s.local.name.as_str();
                                (
                                    format!("import:{src}:default:{local}"),
                                    format!("import {type_kw}{local} from \"{src}\";"),
                                )
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                                let local = s.local.name.as_str();
                                (
                                    format!("import:{src}:*:{local}"),
                                    format!("import {type_kw}* as {local} from \"{src}\";"),
                                )
                            }
                        };
                        order += 10;
                        out.push(SymbolVersion {
                            module: module.to_string(),
                            order,
                            kind: SymbolKind::Import,
                            name: local_name,
                            text,
                            exported: false,
                            refs: Vec::new(),
                            import_source: Some(src.clone()),
                        });
                    }
                } else {
                    order += 10;
                    out.push(SymbolVersion {
                        module: module.to_string(),
                        order,
                        kind: SymbolKind::Import,
                        name: format!("import:{src}:side-effect"),
                        text: format!("import \"{src}\";"),
                        exported: false,
                        refs: Vec::new(),
                        import_source: Some(src),
                    });
                }
            }
            Statement::ExportDeclaration(exp) => {
                order += 10;
                let (kind, name) = classify_decl(&exp.declaration, order);
                let refs = extract_refs(&raw_text, &name);
                out.push(SymbolVersion {
                    module: module.to_string(),
                    order,
                    kind,
                    name,
                    text: raw_text,
                    exported: true,
                    refs,
                    import_source: None,
                });
            }
            Statement::ExportNamedDeclaration(_) => {
                order += 10;
                let name = format!("export#{order}");
                let refs = extract_refs(&raw_text, &name);
                out.push(SymbolVersion {
                    module: module.to_string(),
                    order,
                    kind: SymbolKind::Statement,
                    name,
                    text: raw_text,
                    exported: true,
                    refs,
                    import_source: None,
                });
            }
            Statement::ExportDefaultDeclaration(exp) => {
                order += 10;
                let (kind, name) = match &exp.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => (
                        SymbolKind::Function,
                        f.id.as_ref()
                            .map(|id| id.name.as_str().to_string())
                            .unwrap_or_else(|| "default".to_string()),
                    ),
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => (
                        SymbolKind::Class,
                        c.id.as_ref()
                            .map(|id| id.name.as_str().to_string())
                            .unwrap_or_else(|| "default".to_string()),
                    ),
                    _ => (SymbolKind::Const, "default".to_string()),
                };
                let refs = extract_refs(&raw_text, &name);
                out.push(SymbolVersion {
                    module: module.to_string(),
                    order,
                    kind,
                    name,
                    text: raw_text,
                    exported: true,
                    refs,
                    import_source: None,
                });
            }
            Statement::FunctionDeclaration(f) => {
                order += 10;
                let name =
                    f.id.as_ref()
                        .map(|id| id.name.as_str().to_string())
                        .unwrap_or_else(|| format!("fn#{order}"));
                let refs = extract_refs(&raw_text, &name);
                out.push(SymbolVersion {
                    module: module.to_string(),
                    order,
                    kind: SymbolKind::Function,
                    name,
                    text: raw_text,
                    exported: false,
                    refs,
                    import_source: None,
                });
            }
            Statement::ClassDeclaration(c) => {
                order += 10;
                let name =
                    c.id.as_ref()
                        .map(|id| id.name.as_str().to_string())
                        .unwrap_or_else(|| format!("class#{order}"));
                let refs = extract_refs(&raw_text, &name);
                out.push(SymbolVersion {
                    module: module.to_string(),
                    order,
                    kind: SymbolKind::Class,
                    name,
                    text: raw_text,
                    exported: false,
                    refs,
                    import_source: None,
                });
            }
            Statement::TSInterfaceDeclaration(i) => {
                order += 10;
                let name = i.id.name.as_str().to_string();
                let refs = extract_refs(&raw_text, &name);
                out.push(SymbolVersion {
                    module: module.to_string(),
                    order,
                    kind: SymbolKind::Interface,
                    name,
                    text: raw_text,
                    exported: false,
                    refs,
                    import_source: None,
                });
            }
            Statement::TSTypeAliasDeclaration(t) => {
                order += 10;
                let name = t.id.name.as_str().to_string();
                let refs = extract_refs(&raw_text, &name);
                out.push(SymbolVersion {
                    module: module.to_string(),
                    order,
                    kind: SymbolKind::TypeAlias,
                    name,
                    text: raw_text,
                    exported: false,
                    refs,
                    import_source: None,
                });
            }
            Statement::TSEnumDeclaration(e) => {
                order += 10;
                let name = e.id.name.as_str().to_string();
                let refs = extract_refs(&raw_text, &name);
                out.push(SymbolVersion {
                    module: module.to_string(),
                    order,
                    kind: SymbolKind::Enum,
                    name,
                    text: raw_text,
                    exported: false,
                    refs,
                    import_source: None,
                });
            }
            Statement::VariableDeclaration(v) => {
                order += 10;
                let name =
                    first_binding_name(&v.declarations).unwrap_or_else(|| format!("var#{order}"));
                let refs = extract_refs(&raw_text, &name);
                out.push(SymbolVersion {
                    module: module.to_string(),
                    order,
                    kind: SymbolKind::Const,
                    name,
                    text: raw_text,
                    exported: false,
                    refs,
                    import_source: None,
                });
            }
            _ => {
                order += 10;
                let name = format!("stmt#{order}");
                let refs = extract_refs(&raw_text, &name);
                out.push(SymbolVersion {
                    module: module.to_string(),
                    order,
                    kind: SymbolKind::Statement,
                    name,
                    text: raw_text,
                    exported: false,
                    refs,
                    import_source: None,
                });
            }
        }
    }

    Ok(out)
}

fn classify_decl(decl: &Declaration<'_>, order: u32) -> (SymbolKind, String) {
    match decl {
        Declaration::FunctionDeclaration(f) => (
            SymbolKind::Function,
            f.id.as_ref()
                .map(|id| id.name.as_str().to_string())
                .unwrap_or_else(|| format!("fn#{order}")),
        ),
        Declaration::ClassDeclaration(c) => (
            SymbolKind::Class,
            c.id.as_ref()
                .map(|id| id.name.as_str().to_string())
                .unwrap_or_else(|| format!("class#{order}")),
        ),
        Declaration::TSInterfaceDeclaration(i) => {
            (SymbolKind::Interface, i.id.name.as_str().into())
        }
        Declaration::TSTypeAliasDeclaration(t) => {
            (SymbolKind::TypeAlias, t.id.name.as_str().into())
        }
        Declaration::TSEnumDeclaration(e) => (SymbolKind::Enum, e.id.name.as_str().into()),
        Declaration::VariableDeclaration(v) => (
            SymbolKind::Const,
            first_binding_name(&v.declarations).unwrap_or_else(|| format!("const#{order}")),
        ),
        _ => (SymbolKind::Statement, format!("decl#{order}")),
    }
}

fn first_binding_name(decls: &[oxc_ast::ast::VariableDeclarator<'_>]) -> Option<String> {
    let d = decls.first()?;
    match &d.id {
        BindingPattern::BindingIdentifier(id) => Some(id.name.as_str().to_string()),
        _ => None,
    }
}

/// Extract referenced identifier tokens from source text (excluding JS/TS keywords & `self_name`).
pub fn extract_refs(text: &str, self_name: &str) -> Vec<String> {
    const KEYWORDS: &[&str] = &[
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "from",
        "function",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "interface",
        "let",
        "new",
        "null",
        "number",
        "boolean",
        "string",
        "void",
        "any",
        "unknown",
        "never",
        "object",
        "of",
        "private",
        "protected",
        "public",
        "readonly",
        "return",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "type",
        "typeof",
        "undefined",
        "var",
        "while",
        "yield",
        "as",
        "is",
        "keyof",
        "infer",
        "extends",
    ];
    let mut set = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Skip string literals & single-line comments so prose doesn't pollute refs.
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if matches!(bytes[i], b'"' | b'\'' | b'`') {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' || bytes[i] == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let ident = &text[start..i];
            if ident != self_name && !KEYWORDS.contains(&ident) {
                set.insert(ident.to_string());
            }
        } else {
            i += 1;
        }
    }
    set.into_iter().collect()
}

/// Deterministically assemble a module's source code from its symbols:
/// 1. Imports grouped & sorted by source/text.
/// 2. Non-import symbols sorted by `(order, name)`, separated by one blank line.
pub fn assemble_module(symbols: &[&SymbolVersion]) -> String {
    let mut imports: Vec<&SymbolVersion> = Vec::new();
    let mut decls: Vec<&SymbolVersion> = Vec::new();
    for &s in symbols {
        if s.kind == SymbolKind::Import {
            imports.push(s);
        } else {
            decls.push(s);
        }
    }
    imports.sort_by(|a, b| {
        a.import_source
            .cmp(&b.import_source)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.text.cmp(&b.text))
    });
    decls.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.name.cmp(&b.name)));

    let mut sections: Vec<String> = Vec::new();
    if !imports.is_empty() {
        let mut imp_lines: Vec<&str> = imports.iter().map(|s| s.text.trim()).collect();
        imp_lines.dedup();
        sections.push(imp_lines.join("\n"));
    }
    for d in decls {
        sections.push(d.text.trim().to_string());
    }
    if sections.is_empty() {
        String::new()
    } else {
        let mut out = sections.join("\n\n");
        out.push('\n');
        out
    }
}

/// Match newly parsed symbols for `module` against existing symbols in `existing_tree`:
/// 1. Exact `(kind, name)` match in the same module keeps the existing `SymbolKey`.
/// 2. Unmatched symbols with identical normalized body (everything after the declaration name)
///    keep the existing `SymbolKey` (automatic rename detection!).
/// 3. Remaining symbols receive fresh ULID `SymbolKey`s.
pub fn match_imported_symbols<F>(
    module: &str,
    parsed: Vec<SymbolVersion>,
    existing_tree: &Tree,
    mut resolve: F,
) -> Vec<(SymbolKey, SymbolVersion)>
where
    F: FnMut(&ContentHash) -> Option<SymbolVersion>,
{
    let mut existing_in_mod: Vec<(SymbolKey, SymbolVersion)> = Vec::new();
    for (k, h) in &existing_tree.symbols {
        if let Some(v) = resolve(h)
            && v.module == module
        {
            existing_in_mod.push((k.clone(), v));
        }
    }

    let mut used_existing = BTreeSet::new();
    let mut matched: Vec<Option<SymbolKey>> = vec![None; parsed.len()];

    // Pass 1: match by exact `(kind, name)`.
    for (i, sym) in parsed.iter().enumerate() {
        if let Some((k, _)) = existing_in_mod
            .iter()
            .find(|(k, v)| !used_existing.contains(k) && v.kind == sym.kind && v.name == sym.name)
        {
            used_existing.insert(k.clone());
            matched[i] = Some(k.clone());
        }
    }

    // Pass 2: rename detection — match remaining symbols by normalized body fingerprint.
    let mut body_index: BTreeMap<(SymbolKind, String), Vec<SymbolKey>> = BTreeMap::new();
    for (k, v) in &existing_in_mod {
        if !used_existing.contains(k) {
            body_index
                .entry((v.kind, body_fingerprint(v)))
                .or_default()
                .push(k.clone());
        }
    }
    for (i, sym) in parsed.iter().enumerate() {
        if matched[i].is_some() {
            continue;
        }
        let fp = (sym.kind, body_fingerprint(sym));
        if let Some(cands) = body_index.get_mut(&fp)
            && let Some(k) = cands.pop()
        {
            used_existing.insert(k.clone());
            matched[i] = Some(k);
        }
    }

    parsed
        .into_iter()
        .zip(matched)
        .map(|(sym, key_opt)| (key_opt.unwrap_or_default(), sym))
        .collect()
}

/// Normalize a symbol's text by replacing its own identifier name with `__SELF__`, so renaming
/// `function foo(x) { return x + 1; }` -> `function bar(x) { return x + 1; }` yields an identical body.
fn body_fingerprint(v: &SymbolVersion) -> String {
    if v.name.is_empty() || v.kind == SymbolKind::Import {
        return v.text.clone();
    }
    v.text.replacen(&v.name, "__SELF__", 1)
}
