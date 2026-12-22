#![forbid(unsafe_code)]

use std::{
    collections::{BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
};

use syn::{
    Expr, ExprMethodCall, FnArg, ImplItemFn, ItemFn, ItemType, Local, Pat, Signature, TraitItemFn,
    Type, UseTree,
    visit::{self, Visit},
};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-changed=src");
    check_limits_boundary();
}

fn collect_rs_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn is_quota_ident(name: &str) -> bool {
    matches!(name, "LimitsSnapshot" | "PollLimits")
}

fn path_has_ident(path: &syn::Path, wanted: &dyn Fn(&str) -> bool) -> bool {
    path.segments
        .iter()
        .any(|segment| wanted(&segment.ident.to_string()))
}

struct TypeFinder {
    wanted: fn(&str) -> bool,
    found: bool,
}

impl<'ast> Visit<'ast> for TypeFinder {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        if path_has_ident(path, &self.wanted) {
            self.found = true;
        }
        visit::visit_path(self, path);
    }
}

fn type_mentions(ty: &Type, wanted: fn(&str) -> bool) -> bool {
    let mut finder = TypeFinder {
        wanted,
        found: false,
    };
    finder.visit_type(ty);
    finder.found
}

struct AliasCollector {
    names: BTreeSet<String>,
}

impl<'ast> Visit<'ast> for AliasCollector {
    fn visit_item_type(&mut self, node: &'ast ItemType) {
        if type_mentions(&node.ty, is_quota_ident) {
            self.names.insert(node.ident.to_string());
        }
    }

    fn visit_use_tree(&mut self, tree: &'ast UseTree) {
        match tree {
            UseTree::Path(path) => self.visit_use_tree(&path.tree),
            UseTree::Group(group) => {
                for item in &group.items {
                    self.visit_use_tree(item);
                }
            }
            UseTree::Rename(rename) => {
                if is_quota_ident(&rename.ident.to_string())
                    || self.names.contains(&rename.ident.to_string())
                {
                    self.names.insert(rename.rename.to_string());
                }
            }
            UseTree::Name(_) | UseTree::Glob(_) => {}
        }
    }
}

fn quota_names(file: &syn::File) -> BTreeSet<String> {
    let mut collector = AliasCollector {
        names: ["LimitsSnapshot", "PollLimits"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    };
    collector.visit_file(file);
    // Псевдонимы цепочек `type A = B` раскрываются до неподвижной точки.
    loop {
        let before = collector.names.len();
        let names = collector.names.clone();
        let mut second = AliasCollector {
            names: names.clone(),
        };
        second.visit_file(file);
        for name in &second.names {
            if !names.contains(name) {
                collector.names.insert(name.clone());
            }
        }
        if collector.names.len() == before {
            break;
        }
    }
    collector.names
}

fn is_control_down_type(ty: &Type) -> bool {
    type_mentions(ty, |name| name == "ControlDown")
}

fn collect_pat_idents(pat: &Pat, out: &mut HashSet<String>) {
    struct Collector<'a> {
        out: &'a mut HashSet<String>,
    }
    impl<'ast> Visit<'ast> for Collector<'_> {
        fn visit_pat_ident(&mut self, node: &'ast syn::PatIdent) {
            self.out.insert(node.ident.to_string());
        }
    }
    let mut collector = Collector { out };
    collector.visit_pat(pat);
}

fn raw_param_names(sig: &Signature) -> HashSet<String> {
    let mut names = HashSet::new();
    for input in &sig.inputs {
        if let FnArg::Typed(typed) = input
            && is_control_down_type(&typed.ty)
        {
            collect_pat_idents(&typed.pat, &mut names);
        }
    }
    names
}

struct ExprMentions<'a> {
    vars: &'a HashSet<String>,
    found: bool,
}

impl<'ast> Visit<'ast> for ExprMentions<'_> {
    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        if node.qself.is_none()
            && node.path.segments.len() == 1
            && self.vars.contains(&node.path.segments[0].ident.to_string())
        {
            self.found = true;
        }
        visit::visit_expr_path(self, node);
    }
}

fn expr_mentions(expr: &Expr, vars: &HashSet<String>) -> bool {
    if vars.is_empty() {
        return false;
    }
    let mut finder = ExprMentions { vars, found: false };
    finder.visit_expr(expr);
    finder.found
}

fn expr_is_var(expr: &Expr, vars: &HashSet<String>) -> bool {
    match expr {
        Expr::Path(path)
            if path.qself.is_none()
                && path.path.segments.len() == 1
                && vars.contains(&path.path.segments[0].ident.to_string()) =>
        {
            true
        }
        Expr::Reference(reference) => expr_is_var(&reference.expr, vars),
        Expr::Paren(paren) => expr_is_var(&paren.expr, vars),
        Expr::Group(group) => expr_is_var(&group.expr, vars),
        _ => false,
    }
}

struct LegacyCallFinder {
    found: bool,
}

impl<'ast> Visit<'ast> for LegacyCallFinder {
    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let method = node.method.to_string();
        if matches!(
            method.as_str(),
            "legacy_control_channel" | "legacy_control_channel_for_connection"
        ) {
            self.found = true;
        }
        visit::visit_expr_method_call(self, node);
    }
}

fn expr_has_legacy_call(expr: &Expr) -> bool {
    let mut finder = LegacyCallFinder { found: false };
    finder.visit_expr(expr);
    finder.found
}

struct BoundaryVisitor<'a> {
    relative: &'a str,
    boundary: bool,
    checks_sender: bool,
    names: BTreeSet<String>,
    violations: Vec<String>,
    raw_vars: HashSet<String>,
    channel_vars: HashSet<String>,
    fn_name: Option<String>,
}

impl<'a> BoundaryVisitor<'a> {
    fn violation(&mut self, message: String) {
        self.violations
            .push(format!("{}: {message}", self.relative));
    }

    fn with_fn_scope(&mut self, name: String, raw: HashSet<String>, visit: impl FnOnce(&mut Self)) {
        let saved_raw = std::mem::replace(&mut self.raw_vars, raw);
        let saved_channels = std::mem::take(&mut self.channel_vars);
        let saved_name = self.fn_name.replace(name);
        visit(self);
        self.raw_vars = saved_raw;
        self.channel_vars = saved_channels;
        self.fn_name = saved_name;
    }
}

impl<'ast> Visit<'ast> for BoundaryVisitor<'_> {
    fn visit_item_use(&mut self, _node: &'ast syn::ItemUse) {
        // Импорт нужен законному разбору кадров и не создаёт и не отправляет кадр.
    }

    fn visit_pat(&mut self, _node: &'ast Pat) {
        // Сопоставление варианта в шаблоне — классификация, а не конструкция.
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if !self.boundary {
            for segment in &path.segments {
                let name = segment.ident.to_string();
                if self.names.contains(&name) {
                    // Один раз на путь, даже если имя повторяется в аргументах.
                    if !self.violations.iter().any(|violation| {
                        violation.contains(&format!(
                            "forbidden quota variant identifier {name} outside limits_boundary.rs"
                        ))
                    }) {
                        self.violation(format!(
                            "forbidden quota variant identifier {name} outside limits_boundary.rs"
                        ));
                    }
                    break;
                }
            }
        }
        visit::visit_path(self, path);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        let name = node.sig.ident.to_string();
        let raw = raw_param_names(&node.sig);
        self.with_fn_scope(name, raw, |visitor| {
            visit::visit_signature(visitor, &node.sig);
            visitor.visit_block(&node.block);
        });
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        let name = node.sig.ident.to_string();
        let raw = raw_param_names(&node.sig);
        self.with_fn_scope(name, raw, |visitor| {
            visit::visit_signature(visitor, &node.sig);
            visitor.visit_block(&node.block);
        });
    }

    fn visit_trait_item_fn(&mut self, node: &'ast TraitItemFn) {
        let name = node.sig.ident.to_string();
        let raw = raw_param_names(&node.sig);
        self.with_fn_scope(name, raw, |visitor| {
            visit::visit_signature(visitor, &node.sig);
            if let Some(block) = &node.default {
                visitor.visit_block(block);
            }
        });
    }

    fn visit_local(&mut self, node: &'ast Local) {
        visit::visit_local(self, node);
        let Some(init) = &node.init else {
            return;
        };
        let raw_alias = expr_is_var(&init.expr, &self.raw_vars);
        let channel_alias =
            expr_mentions(&init.expr, &self.channel_vars) || expr_has_legacy_call(&init.expr);
        if raw_alias {
            collect_pat_idents(&node.pat, &mut self.raw_vars);
        }
        if channel_alias {
            collect_pat_idents(&node.pat, &mut self.channel_vars);
        }
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        if node
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "try_stream")
        {
            let source = format!("{{{}}}", node.tokens);
            match syn::parse_str::<syn::Block>(&source) {
                Ok(block) => self.visit_block(&block),
                Err(error) => {
                    self.violation(format!("cannot parse try_stream! body: {error}"));
                }
            }
        }
        visit::visit_macro(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let method = node.method.to_string();
        if matches!(method.as_str(), "is_none" | "is_some")
            && let Expr::MethodCall(inner) = &*node.receiver
            && matches!(
                inner.method.to_string().as_str(),
                "command_sender" | "command_session"
            )
        {
            // Проверка наличия отправителя не является отправкой.
            return;
        }
        if self.checks_sender {
            if method == "command_sender" {
                self.violation(
                    "forbidden raw ControlDown dispatch via command_sender outside limits_boundary.rs"
                        .to_owned(),
                );
            }
            if method == "command_session"
                && !self.relative.ends_with("src/secrets.rs")
                && !self.relative.ends_with("src/outbox.rs")
            {
                self.violation(
                    "forbidden raw ControlDown dispatch via command_session outside limits_boundary.rs"
                        .to_owned(),
                );
            }
            if matches!(method.as_str(), "send" | "try_send" | "try_reserve") {
                if node
                    .args
                    .iter()
                    .any(|arg| expr_mentions(arg, &self.raw_vars))
                {
                    let name = self.fn_name.as_deref().unwrap_or("<closure>");
                    self.violation(format!(
                        "forbidden raw ControlDown dispatch bypass of limits_boundary.rs in fn {name}"
                    ));
                }
                if expr_mentions(&node.receiver, &self.channel_vars)
                    || expr_has_legacy_call(&node.receiver)
                {
                    self.violation(
                        "forbidden raw ControlDown dispatch via legacy control channel outside limits_boundary.rs"
                            .to_owned(),
                    );
                }
            }
        }
        visit::visit_expr_method_call(self, node);
    }
}

fn check_limits_boundary() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let src = manifest.join("src");
    let mut violations = Vec::new();
    for path in collect_rs_files(&src) {
        let relative = path
            .strip_prefix(&manifest)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(&path).expect("read hub source");
        let file = syn::parse_file(&source).unwrap_or_else(|error| {
            panic!("limits boundary guard: cannot parse {relative}: {error}")
        });
        let boundary = relative.ends_with("src/limits_boundary.rs");
        let session = relative.ends_with("src/session.rs");
        let names = quota_names(&file);
        let mut visitor = BoundaryVisitor {
            relative: &relative,
            boundary,
            checks_sender: !boundary && !session,
            names,
            violations: Vec::new(),
            raw_vars: HashSet::new(),
            channel_vars: HashSet::new(),
            fn_name: None,
        };
        visitor.visit_file(&file);
        violations.extend(visitor.violations);
    }
    if !violations.is_empty() {
        for violation in &violations {
            eprintln!("limits boundary violation: {violation}");
        }
        panic!(
            "limits boundary guard rejected {} operation(s)",
            violations.len()
        );
    }
}
