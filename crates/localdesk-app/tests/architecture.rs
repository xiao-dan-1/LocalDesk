//! Production boundaries, independent of the platform running the tests.
#![cfg(test)]
use proc_macro2::{TokenStream, TokenTree};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use syn::{
    spanned::Spanned,
    visit::{self, Visit},
    Attribute, Item, Meta,
};

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap_or_else(|| panic!("app outside workspace"))
}

trait ItemAttrs {
    fn attrs(&self) -> &[Attribute];
}
impl ItemAttrs for Item {
    fn attrs(&self) -> &[Attribute] {
        match self {
            Item::Const(x) => &x.attrs,
            Item::Enum(x) => &x.attrs,
            Item::ExternCrate(x) => &x.attrs,
            Item::Fn(x) => &x.attrs,
            Item::ForeignMod(x) => &x.attrs,
            Item::Impl(x) => &x.attrs,
            Item::Macro(x) => &x.attrs,
            Item::Mod(x) => &x.attrs,
            Item::Static(x) => &x.attrs,
            Item::Struct(x) => &x.attrs,
            Item::Trait(x) => &x.attrs,
            Item::TraitAlias(x) => &x.attrs,
            Item::Type(x) => &x.attrs,
            Item::Union(x) => &x.attrs,
            Item::Use(x) => &x.attrs,
            Item::Verbatim(_) => &[],
            _ => &[],
        }
    }
}

// Evaluate with test=false and all platform/feature predicates unknown.
fn cfg_value(meta: &Meta) -> Option<bool> {
    if meta.path().is_ident("test") {
        return Some(false);
    }
    let Meta::List(list) = meta else { return None };
    let args = list
        .parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)
        .ok()?;
    if list.path.is_ident("not") {
        return cfg_value(args.first()?).map(|x| !x);
    }
    let all = list.path.is_ident("all");
    if !all && !list.path.is_ident("any") {
        return None;
    }
    let mut value = Some(all);
    for arg in args {
        match cfg_value(&arg) {
            Some(v) if v != all => return Some(v),
            None => value = None,
            _ => {}
        }
    }
    value
}
fn test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().filter(|a| a.path().is_ident("cfg")).any(|a| {
        cfg_value(
            &a.parse_args()
                .unwrap_or_else(|e| panic!("cfg predicate: {e}")),
        ) == Some(false)
    })
}

const EDGES: &[(&str, &str)] = &[
    ("viewer", "host"),
    ("viewer", "quinn"),
    ("host", "viewer"),
    ("cuda_gl", "viewer"),
    ("cuda_gl", "osd"),
];
const TELEMETRY: &[&str] = &[
    "VideoSender",
    "SendPressure",
    "FrameRequest",
    "PendingWrite",
    "send_video_frame_until",
    "RateSnapshot",
];
const UI: &[&str] = &[
    "conn_state",
    "reconnect_banner",
    "ctrl_slot",
    "host_locked",
    "input_block_reason",
    "ui_closed",
];
const FLAT: &[&str] = &[
    "last_pli_at",
    "pli_attempts",
    "failure_since_pli",
    "gap_deadline",
    "read_deadline",
];
#[derive(Clone, Copy)]
enum Definition {
    Struct,
    Enum,
    Function,
}
impl Definition {
    fn matches(self, item: &Item, name: &str) -> bool {
        match (self, item) {
            (Self::Struct, Item::Struct(s)) => s.ident == name,
            (Self::Enum, Item::Enum(e)) => e.ident == name,
            (Self::Function, Item::Fn(f)) => f.sig.ident == name,
            _ => false,
        }
    }
}

const REQUIRED: &[(&str, &str, Definition)] = &[
    ("transport::pairing_uri", "PairingUri", Definition::Struct),
    ("control::qr", "QrCode", Definition::Struct),
    ("control::shortcuts", "ViewerShortcutAction", Definition::Enum),
    ("control::shortcuts", "validate_shortcuts", Definition::Function),
    ("transport::lan_mdns", "MdnsServiceInfo", Definition::Struct),
    ("transport", "AdmittedIncoming", Definition::Struct),
    ("transport::auth_limit", "PairingAuthLimiter", Definition::Struct),
    ("transport::auth_limit", "constant_time_eq", Definition::Function),
    ("app::viewer::toolbar", "ViewerToolbarState", Definition::Struct),
    ("app::viewer::shared", "ViewerUiShared", Definition::Struct),
    (
        "app::viewer::sdl_loop",
        "run_sdl_inner",
        Definition::Function,
    ),
    ("session::reorder", "RecoveryPhase", Definition::Enum),
    ("session::reorder", "VideoReorderBuffer", Definition::Struct),
];

#[derive(Default)]
struct Report {
    edges: BTreeMap<String, BTreeSet<String>>,
    files: BTreeMap<PathBuf, (String, PathBuf, [usize; 3])>,
    bad: Vec<String>,
}

impl Report {
    fn file(&mut self, path: &Path, module: &str, dir: &Path) {
        let src = fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        self.source(path, module, dir, &src)
    }
    fn source(&mut self, path: &Path, module: &str, dir: &Path, src: &str) {
        let file = parse(src);
        if test_only(&file.attrs) {
            return;
        }
        let mut root = Scan::new(module);
        for attr in &file.attrs {
            root.visit_attribute(attr);
        }
        self.bad.extend(root.bad);
        let items = &file.items;
        let head = items
            .first()
            .map_or(src.len(), |i| i.span().byte_range().start);
        let middle = items
            .iter()
            .find(|i| test_only(i.attrs()))
            .map(|i| i.span().byte_range().end)
            .unwrap_or_else(|| {
                items
                    .get(items.len() / 2)
                    .map_or(head, |i| i.span().byte_range().start)
            });
        self.files.insert(
            path.into(),
            (module.into(), dir.into(), [head, middle, src.len()]),
        );
        self.items(
            module,
            items,
            dir,
            path.parent()
                .unwrap_or_else(|| panic!("missing source directory")),
        );
    }
    fn items(&mut self, module: &str, items: &[Item], dir: &Path, path_base: &Path) {
        let mut scan = Scan::new(module);
        for item in items {
            if test_only(item.attrs()) {
                continue;
            }
            let Item::Mod(m) = item else {
                scan.visit_item(item);
                continue;
            };
            for attr in &m.attrs {
                scan.visit_attribute(attr);
            }
            if module == "app::cuda_gl" && m.ident == "scaling" {
                scan.fail("scaling must be test-only");
            }
            let name = m.ident.to_string();
            let child = format!("{module}::{name}");
            let explicit = m.attrs.iter().find(|a| a.path().is_ident("path")).map(|a| {
                let Meta::NameValue(v) = &a.meta else {
                    panic!("invalid path")
                };
                let syn::Expr::Lit(l) = &v.value else {
                    panic!("invalid path")
                };
                let syn::Lit::Str(s) = &l.lit else {
                    panic!("invalid path")
                };
                path_base.join(s.value())
            });
            let nested = dir.join(&name);
            if let Some((_, body)) = &m.content {
                let base = explicit.as_ref().unwrap_or(&nested);
                self.items(&child, body, base, base);
            } else if let Some(file) = explicit {
                self.file(
                    &file,
                    &child,
                    file.parent()
                        .unwrap_or_else(|| panic!("missing source directory")),
                );
            } else {
                let direct = dir.join(format!("{name}.rs"));
                let file = if direct.is_file() {
                    direct
                } else {
                    nested.join("mod.rs")
                };
                self.file(&file, &child, &nested);
            }
        }
        for &(owner, required, kind) in REQUIRED {
            if module == owner
                && !items
                    .iter()
                    .any(|item| kind.matches(item, required) && !test_only(item.attrs()))
            {
                scan.fail(&format!("missing {required}"))
            }
        }
        self.bad.extend(scan.bad);
        if let Some(owner) = module
            .strip_prefix("app::")
            .and_then(|s| s.split("::").next())
        {
            self.edges
                .entry(owner.into())
                .or_default()
                .extend(scan.deps);
        }
    }
    fn cycles(&mut self) {
        // Top-level application layers. References inside a layer are not edges.
        while !self.edges.is_empty() {
            let names: BTreeSet<_> = self.edges.keys().cloned().collect();
            self.edges.retain(|_, targets| !targets.is_disjoint(&names));
            if self.edges.len() == names.len() {
                self.bad
                    .push(format!("production module cycle {:?}", self.edges));
                break;
            }
        }
    }
}
fn parse(src: &str) -> syn::File {
    syn::parse_file(src).unwrap_or_else(|e| panic!("source parse error: {e}"))
}
fn analyze(root: &Path) -> Report {
    let mut r = Report::default();
    for name in [
        "app", "session", "web", "ffi", "desktop", "transport", "control", "proto", "core",
        "media", "capture-linux", "capture-windows", "cli",
    ] {
        let dir = root.join(format!("crates/localdesk-{name}/src"));
        for path in [
            dir.join("lib.rs"),
            dir.join("main.rs"),
            dir.join("bin/uniffi-bindgen.rs"),
        ] {
            if path.is_file() {
                r.file(
                    &path,
                    name,
                    path.parent()
                        .unwrap_or_else(|| panic!("missing source directory")),
                )
            }
        }
    }
    r.cycles();
    r
}

#[derive(Default)]
struct AuthCalls(BTreeSet<String>);
impl<'ast> Visit<'ast> for AuthCalls {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.0.insert(call.method.to_string());
        visit::visit_expr_method_call(self, call)
    }
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = call.func.as_ref() {
            if let Some(last) = path.path.segments.last() {
                self.0.insert(last.ident.to_string());
            }
        }
        visit::visit_expr_call(self, call)
    }
}

struct Scan<'a> {
    module: &'a str,
    deps: BTreeSet<String>,
    bad: Vec<String>,
    manual: bool,
}

const IGNORE_REASON_WHITELIST: &[&str] = &[
    "requires native CUDA NVENC and FFmpeg HEVC NVENC",
    "requires NVIDIA GL, NVDEC and NVENC",
    "requires HEVC NVENC 4:4:4",
    "requires HEVC NVENC 4:4:4; run with --nocapture for recovery metrics",
    "requires HEVC 4:4:4 NVENC/NVDEC, checks VFR 30fps and idle-to-60fps burst bounds",
    "requires NVENC/NVDEC, measures both codecs on 1080p BGRA",
    "requires Linux CUDA and H.264/HEVC NVENC",
    "requires Linux CUDA and HEVC 4:4:4 NVENC",
    "requires Linux CUDA NVENC/NVDEC, run in release mode in isolation",
    "run separately with SDL_VIDEODRIVER=dummy",
    "run in isolation with CUDA_VISIBLE_DEVICES=-1",
    "requires GPU/display",
    "isolated loopback, SDL_VIDEODRIVER=dummy and HEVC NVENC required",
];

const CORE_LINTS: &[&str] = &[
    "unwrap_used",
    "expect_used",
    "panic",
    "unreachable",
    "todo",
    "unimplemented",
    "dbg_macro",
    "unused_must_use",
    "unsafe_op_in_unsafe_fn",
];

fn ignore_reason(attr: &Attribute) -> Option<Option<String>> {
    if !attr.path().is_ident("ignore") {
        return None;
    }
    Some(match &attr.meta {
        Meta::Path(_) => None,
        Meta::NameValue(value) => match &value.value {
            syn::Expr::Lit(expr) => match &expr.lit {
                syn::Lit::Str(reason) if !reason.value().trim().is_empty() => {
                    Some(reason.value())
                }
                _ => Some(String::new()),
            },
            _ => Some(String::new()),
        },
        Meta::List(_) => Some(String::new()),
    })
}

fn core_lint_override(meta: &Meta) -> Option<String> {
    let Meta::List(list) = meta else { return None };
    let conditional = list.path.is_ident("cfg_attr");
    if !conditional && !list.path.is_ident("allow") && !list.path.is_ident("expect") {
        return None;
    }
    let args = list.parse_args_with(
        syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated
    ).ok()?;
    if conditional {
        return args.iter().skip(1).find_map(core_lint_override);
    }
    args.iter().filter_map(|arg| arg.path().segments.last())
        .map(|s| s.ident.to_string())
        .find(|s| CORE_LINTS.contains(&s.as_str()))
}

fn source_files(root: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root).unwrap_or_else(|e| panic!("{}: {e}", root.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            source_files(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}

#[derive(Default)]
struct GlobalGateScan {
    bad: Vec<String>,
    pbt_bad: Vec<String>,
}

impl<'ast> Visit<'ast> for GlobalGateScan {
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if let Some(reason) = ignore_reason(attr) {
            match reason {
                None => self.bad.push("#[ignore] requires a reason".into()),
                Some(reason)
                    if reason != "benchmark" && !reason.starts_with("benchmark:")
                        && !IGNORE_REASON_WHITELIST.contains(&reason.as_str()) =>
                {
                    self.bad.push(format!("#[ignore] reason is not allowlisted: {reason}"));
                }
                _ => {}
            }
        }
        if attr.path().is_ident("cfg_attr") && matches!(&attr.meta, Meta::List(list)
            if list.tokens.to_string().split(|c: char| !c.is_alphanumeric() && c != '_').any(|s| s=="ignore")) {
            self.bad.push("conditional #[ignore]".into());
        }
        visit::visit_attribute(self, attr);
    }

    fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
        if function.sig.ident.to_string().starts_with("pbt_") {
            let has_test = has_test_attribute(&function.attrs);
            let skipped = function.attrs.iter().any(|attr| attr.path().is_ident("ignore")
                || attr.path().is_ident("cfg_attr"));
            if !has_test || skipped {
                self.pbt_bad.push(function.sig.ident.to_string());
            }
        }
        visit::visit_item_fn(self, function);
    }
}

fn scan_all_source_gates(root: &Path) -> GlobalGateScan {
    let mut files = Vec::new();
    source_files(&root.join("crates"), &mut files);
    let mut result = GlobalGateScan::default();
    for path in files {
        let file = parse(&fs::read_to_string(&path).unwrap());
        let mut scan = GlobalGateScan::default();
        scan.visit_file(&file);
        result.bad.extend(scan.bad.into_iter().map(|error| {
            format!("{}: {error}", path.strip_prefix(root).unwrap().display())
        }));
        result.pbt_bad.extend(scan.pbt_bad.into_iter().map(|name| {
            format!("{}: {name}", path.strip_prefix(root).unwrap().display())
        }));
    }
    result
}
impl<'a> Scan<'a> {
    fn new(module: &'a str) -> Self {
        Self {
            module,
            deps: BTreeSet::new(),
            bad: vec![],
            manual: false,
        }
    }
    fn inside(&self, scope: &str) -> bool {
        self.module == scope
            || self
                .module
                .strip_prefix(scope)
                .is_some_and(|rest| rest.starts_with("::"))
    }
    fn fail(&mut self, reason: &str) {
        self.bad.push(format!("{}: {reason}", self.module))
    }
    fn ident(&mut self, name: &str) {
        if self.inside("desktop") && matches!(name.trim_start_matches("r#"), "sdl2" | "localdesk_media" | "Shadow") {
            self.fail(name)
        }
        if name.trim_start_matches("r#") == "accept_incoming" {
            self.fail("unbounded accept_incoming")
        }
        if (self.inside("app::host::telemetry") && TELEMETRY.contains(&name))
            || (self.inside("session::reorder") && name == "MAX_PLI_ATTEMPTS")
            || (self.inside("ffi") && name == "unsafe")
        {
            self.fail(name)
        }
        if self.inside("capture-windows::display_mode::gdi") && name == "CDS_UPDATEREGISTRY" {
            self.fail("persistent display mode");
        }
        if matches!(name.trim_start_matches("r#"), "LoadLibraryA" | "LoadLibraryW") {
            self.fail("bare LoadLibrary call")
        }
    }
    fn record(&mut self, parts: &[String]) {
        let Some(first) = parts.first() else { return };
        for pair in parts.windows(2) {
            if self.inside("desktop")
                && pair[0].trim_start_matches("r#") == "scrollable"
                && pair[1].trim_start_matches("r#") == "default"
            {
                self.fail("scrollable::default carries a nonzero auto-scroll shadow");
            }
            if self.inside("app::host::telemetry") && pair[0] == "tokio" && pair[1] == "spawn" {
                self.fail("tokio::spawn")
            }
            if pair[0] == "PliRequest"
                && matches!(pair[1].as_str(), "User" | "UserKey" | "UserShortcut")
                && (self.inside("app::viewer::session") || (self.inside("session") && !self.manual))
            {
                self.fail("manual PLI")
            }
        }
        let mut scope = self.module.split("::");
        if scope.next() != Some("app") {
            return;
        }
        let Some(owner) = scope.next() else { return };
        let target = match first.as_str() {
            "crate" => parts.get(1),
            "super" | "self" => {
                let up = parts.iter().take_while(|v| v.as_str() == "super").count();
                if up == scope.count() + 1 {
                    parts.get(up)
                } else {
                    None
                }
            }
            "host" | "viewer" | "quinn" if parts.len() > 1 || first == "quinn" => Some(first),
            _ => None,
        };
        if let Some(target) = target.filter(|t| *t != owner) {
            if owner == "viewport" || EDGES.contains(&(owner, target.as_str())) {
                self.fail(&format!("-> {target}"))
            }
            self.deps.insert(target.clone());
        }
    }
    fn add_use_tree(&mut self, tree: &syn::UseTree, prefix: Vec<String>) {
        match tree {
            syn::UseTree::Path(path) => {
                let mut next = prefix;
                next.push(path.ident.to_string());
                self.add_use_tree(&path.tree, next);
            }
            syn::UseTree::Name(name) => {
                let mut full = prefix;
                full.push(name.ident.to_string());
                self.record(&full);
            }
            syn::UseTree::Rename(rename) => {
                let mut full = prefix;
                full.push(rename.ident.to_string());
                self.record(&full);
            }
            syn::UseTree::Glob(_) => self.record(&prefix),
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.add_use_tree(item, prefix.clone());
                }
            }
        }
    }

    fn tokens(&mut self, stream: TokenStream) {
        let mut it = stream.into_iter().peekable();
        while let Some(tok) = it.next() {
            match tok {
                TokenTree::Group(g) => self.tokens(g.stream()),
                TokenTree::Literal(lit) if self.inside("desktop") => {
                    if let Ok(s) = syn::parse_str::<syn::LitStr>(&lit.to_string()) {
                        self.visit_lit_str(&s);
                    }
                }
                TokenTree::Ident(id) => {
                    if self.inside("desktop") && id.to_string().trim_start_matches("r#") == "shadow" {
                        self.fail("quad shadow in macro");
                    }
                    if id == "fn"
                        && (self.inside("web") || self.inside("ffi"))
                        && matches!(it.peek(), Some(TokenTree::Ident(i)) if i=="scan_annex_b")
                    {
                        self.fail("scan_annex_b")
                    }
                    let mut path = vec![id.to_string()];
                    self.ident(&path[0]);
                    while it
                        .next_if(|t| matches!(t,TokenTree::Punct(p) if p.as_char()==':'))
                        .is_some()
                    {
                        if it
                            .next_if(|t| matches!(t,TokenTree::Punct(p) if p.as_char()==':'))
                            .is_none()
                        {
                            break;
                        }
                        let Some(TokenTree::Ident(next)) =
                            it.next_if(|t| matches!(t, TokenTree::Ident(_)))
                        else {
                            break;
                        };
                        self.ident(&next.to_string());
                        path.push(next.to_string());
                    }
                    if path.len() > 1 {
                        self.record(&path)
                    }
                }
                _ => {}
            }
        }
    }
}

fn is_shadow(member: &syn::Member) -> bool {
    matches!(member, syn::Member::Named(name) if name.to_string().trim_start_matches("r#") == "shadow")
}

fn is_default_call(expr: &syn::Expr) -> bool {
    let syn::Expr::Call(call) = expr else { return false };
    let syn::Expr::Path(path) = &*call.func else { return false };
    call.args.is_empty() && path.qself.is_none() && path.path.leading_colon.is_none()
        && path.path.segments.iter().all(|s| s.arguments.is_none())
        && path.path.segments.iter().map(|s| &s.ident).eq(["Default", "default"])
}

impl<'ast> Visit<'ast> for Scan<'_> {
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if let Some(lint) = core_lint_override(&attr.meta) {
            self.fail(&format!("production lint override: {lint}"));
        }
    }
    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if self.inside("capture-windows::display_mode") && item.ident == "TEMPORARY_FLAGS"
            && !matches!(item.expr.as_ref(), syn::Expr::Lit(v) if matches!(&v.lit, syn::Lit::Int(n) if n.base10_digits() == "0")) {
            self.fail("TEMPORARY_FLAGS must be zero");
        }
        visit::visit_item_const(self, item);
    }
    fn visit_lit_str(&mut self, lit: &syn::LitStr) {
        if self.inside("desktop") && lit.value() == "--token" {
            self.fail("forbidden desktop --token");
        }
    }
    fn visit_item(&mut self, item: &'ast Item) {
        if test_only(item.attrs()) {
            return;
        }
        match item {
            Item::Struct(s) => {
                let name = s.ident.to_string();
                if self.module == "transport::lan_mdns" && name == "MdnsServiceInfo" {
                    let fields: BTreeSet<_> = s
                        .fields
                        .iter()
                        .filter_map(|f| f.ident.as_ref().map(ToString::to_string))
                        .collect();
                    let public = [
                        "instance_name",
                        "host_name",
                        "port",
                        "short_fingerprint",
                        "ipv4_addrs",
                    ];
                    if fields != public.map(str::to_owned).into_iter().collect() {
                        self.fail("unexpected mDNS fields");
                    }
                }
                if self.inside("app::viewer") && name == "VideoReorderBuffer" {
                    self.fail("duplicate VideoReorderBuffer")
                }
                if self.inside("app::viewer::telemetry") && name == "AtomicConnState" {
                    self.fail(&name)
                }
                let fields: Vec<_> = s.fields.iter().filter(|f| !test_only(&f.attrs)).collect();
                for (owner, ty, limit, banned) in [
                    ("app::viewer", "ViewerUiShared", 13, UI),
                    ("session::reorder", "VideoReorderBuffer", 10, FLAT),
                ] {
                    if self.inside(owner) && name == ty {
                        if fields.len() > limit {
                            self.fail(&format!("{ty} fields > {limit}"))
                        }
                        for f in &fields {
                            if let Some(id) = &f.ident {
                                if banned.contains(&id.to_string().as_str()) {
                                    self.fail(&format!("{ty}.{id}"))
                                }
                            }
                        }
                        if ty == "VideoReorderBuffer" && !fields.iter().any(|f| {
                            f.ident.as_ref().is_some_and(|i| i == "recovery")
                                && matches!(&f.ty, syn::Type::Path(t) if t.path.is_ident("RecoveryPhase"))
                        }) {
                            self.fail("recovery type")
                        }
                    }
                }
            }
            Item::Enum(e) => {
                if self.inside("app::viewer::telemetry") && e.ident == "ConnState" {
                    self.fail("ConnState")
                }
            }
            Item::Fn(f) if self.inside("app::viewer") && f.sig.ident == "run_sdl_inner" => {
                if f.block.span().end().line - f.sig.fn_token.span.start().line >= 400 {
                    self.fail("run_sdl_inner length")
                }
            }
            Item::Trait(t) if self.inside("ffi") && t.unsafety.is_some() => {
                self.fail("unsafe trait")
            }
            Item::Impl(i) if self.inside("ffi") && i.unsafety.is_some() => self.fail("unsafe impl"),
            Item::ForeignMod(m) if self.inside("ffi") && m.unsafety.is_some() => {
                self.fail("unsafe extern")
            }
            _ => {}
        }
        visit::visit_item(self, item)
    }
    fn visit_field(&mut self, f: &'ast syn::Field) {
        if test_only(&f.attrs) {
            return;
        }
        if self.inside("app::host::delivery")
            && f.ident.as_ref().is_some_and(|i| i == "keyframe")
            && (matches!(f.vis, syn::Visibility::Public(_))
                || matches!(&f.ty,syn::Type::Path(t) if t.path.segments.iter().any(|s|s.ident=="AtomicBool")))
        {
            self.fail("keyframe field")
        }
        visit::visit_field(self, f)
    }
    fn visit_local(&mut self, local: &'ast syn::Local) {
        if !test_only(&local.attrs) {
            visit::visit_local(self, local)
        }
    }
    fn visit_stmt_macro(&mut self, m: &'ast syn::StmtMacro) {
        if !test_only(&m.attrs) {
            visit::visit_stmt_macro(self, m)
        }
    }
    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        if test_only(&f.attrs) {
            return;
        }
        if self.inside("control::ipc") && f.sig.ident == "bind"
            && matches!(f.vis, syn::Visibility::Public(_)) && f.sig.inputs.len() > 1 {
            self.fail("public bind with explicit peer identity");
        }
        if self.module == "transport" {
            let required: &[&str] = match f.sig.ident.to_string().as_str() {
                "complete_handshake" => &["verify_token", "constant_time_eq"],
                "accept_admitted" => &["try_acquire_owned", "admit_connection", "refuse"],
                "set_pairing_token" => &["on_token_rotated"],
                _ => &[],
            };
            let mut calls = AuthCalls::default();
            calls.visit_block(&f.block);
            for name in required {
                if !calls.0.contains(*name) {
                    self.fail(&format!("{} missing {name}", f.sig.ident))
                }
            }
        }
        let before = self.manual;
        self.manual = matches!(self.module, "session::engine" | "ffi::session")
            && f.sig.ident == "request_keyframe";
        visit::visit_impl_item_fn(self, f);
        self.manual = before;
    }
    // iced_tiny_skia 0.14 draws every quad shadow outside the damage mask.
    // Access through a field can also mutate nested color/opacity or borrow it.
    fn visit_expr_field(&mut self, field: &'ast syn::ExprField) {
        if self.inside("desktop") && is_shadow(&field.member) && !test_only(&field.attrs) {
            self.fail("quad shadow access");
        }
        visit::visit_expr_field(self, field);
    }
    fn visit_field_value(&mut self, field: &'ast syn::FieldValue) {
        if self.inside("desktop") && is_shadow(&field.member) && !test_only(&field.attrs)
            && !is_default_call(&field.expr)
        {
            self.fail("quad shadow must be Default::default()");
        }
        visit::visit_field_value(self, field);
    }
    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        if self.inside("transport") && matches!(expr.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_)) {
            let mut calls = AuthCalls::default();
            calls.visit_expr_binary(expr);
            if calls.0.contains("current_pairing_token") {
                self.fail("direct pairing token comparison")
            }
        }
        visit::visit_expr_binary(self, expr)
    }
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if self.inside("app::viewer::sdl_loop")
            && call.method.to_string().trim_start_matches("r#") == "restore"
        {
            self.fail("direct restore bypasses focus_viewer_window");
        }
        if self.inside("desktop") && call.method.to_string().trim_start_matches("r#") == "shadow" {
            self.fail("quad shadow builder");
        }
        if call.method == "request_keyframe"
            && (self.inside("app::viewer::session")
                || self.inside("session::receive")
                || (self.inside("ffi") && !self.manual))
        {
            self.fail("manual keyframe call")
        }
        visit::visit_expr_method_call(self, call)
    }
    fn visit_type_bare_fn(&mut self, f: &'ast syn::TypeBareFn) {
        if self.inside("ffi") && f.unsafety.is_some() {
            self.fail("unsafe fn type")
        }
        visit::visit_type_bare_fn(self, f)
    }
    fn visit_signature(&mut self, s: &'ast syn::Signature) {
        if self.inside("ffi") && s.unsafety.is_some() {
            self.fail("unsafe fn")
        }
        if (self.inside("web") || self.inside("ffi")) && s.ident == "scan_annex_b" {
            self.fail("scan_annex_b")
        }
        visit::visit_signature(self, s)
    }
    fn visit_expr_unsafe(&mut self, e: &'ast syn::ExprUnsafe) {
        if self.inside("ffi") && !test_only(&e.attrs) {
            self.fail("unsafe block")
        }
        visit::visit_expr_unsafe(self, e)
    }
    fn visit_path(&mut self, p: &'ast syn::Path) {
        self.record(
            &p.segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect::<Vec<_>>(),
        );
        visit::visit_path(self, p);
    }
    fn visit_ident(&mut self, id: &'ast syn::Ident) {
        self.ident(&id.to_string())
    }
    fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
        self.add_use_tree(&u.tree, vec![]);
        visit::visit_item_use(self, u)
    }
    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        self.visit_path(&m.path);
        self.tokens(m.tokens.clone())
    }
}

const RENDERER_PATCH: &str = "third_party/iced_tiny_skia";

fn renderer_patch_ok(root: &toml::Table, renderer: &toml::Table) -> bool {
    let Some(patch) = root.get("patch").and_then(toml::Value::as_table) else { return false };
    let Some(registry) = patch.get("crates-io").and_then(toml::Value::as_table) else { return false };
    let Some(source) = registry.get("iced_tiny_skia").and_then(toml::Value::as_table) else { return false };
    let Some(deps) = renderer.get("dependencies").and_then(toml::Value::as_table) else { return false };
    patch.len() == 1 && registry.len() == 1 && source.len() == 1
        && source.get("path").and_then(toml::Value::as_str) == Some(RENDERER_PATCH)
        && renderer["package"]["name"].as_str() == Some("iced_tiny_skia")
        && renderer["package"]["version"].as_str() == Some("0.14.1")
        && renderer["lints"]["rust"]["unsafe_code"].as_str() == Some("deny")
        && !renderer.contains_key("build-dependencies")
        && !renderer.contains_key("target")
        && deps.iter().all(|(key, value)| {
            matches!(key.as_str(), "bytemuck" | "cosmic-text" | "iced_debug" | "iced_graphics"
                | "kurbo" | "log" | "resvg" | "rustc-hash" | "softbuffer" | "tiny-skia")
                && value.get("package").is_none() && value.get("path").is_none()
                && value.get("git").is_none()
        })
}

#[test]
fn desktop_renderer_patch_is_pinned() {
    let manifest = fs::read_to_string(repo().join(RENDERER_PATCH).join("Cargo.toml")).unwrap();
    let renderer = manifest.parse::<toml::Table>().unwrap();
    let root = format!("[patch.crates-io]\niced_tiny_skia = {{path = '{RENDERER_PATCH}'}}\n");
    let valid = root.parse::<toml::Table>().unwrap();
    assert!(renderer_patch_ok(&valid, &renderer));
    for bad in [
        format!("{root}extra = {{path = 'other'}}"),
        root.replace(RENDERER_PATCH, "../outside"),
        root.replace("crates-io", "another-registry"),
    ] {
        assert!(!renderer_patch_ok(&bad.parse().unwrap(), &renderer));
    }
    for bad in [
        manifest.replace("unsafe_code = \"deny\"", "unsafe_code = \"allow\""),
        format!("{manifest}\n[dependencies.wgpu]\nversion = '1'"),
    ] {
        assert!(!renderer_patch_ok(&valid, &bad.parse().unwrap()));
    }
}

#[test]
fn workspace_contract() {
    let crates = repo().join("crates");
    let app = crates.join("localdesk-app");
    let mut engine = 0;
    let manifests: BTreeSet<_> = fs::read_dir(crates)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("Cargo.toml"))
        .filter(|path| path.is_file())
        .collect();
    let output = Command::new(env!("CARGO"))
        .current_dir(app)
        .args([
            "metadata",
            "--format-version=1",
            "--no-deps",
            "--offline",
            "--locked",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages = metadata["packages"].as_array().unwrap();
    let expected = BTreeSet::from([
        "localdesk-cli",
        "localdesk-session",
        "localdesk-app",
        "localdesk-control",
        "localdesk-desktop",
        "localdesk-proto",
        "localdesk-core",
        "localdesk-transport",
        "localdesk-media",
        "localdesk-capture-linux",
        "localdesk-capture-windows",
        "localdesk-web",
        "localdesk-ffi",
    ]);
    let mut seen = BTreeSet::new();
    let mut checked = BTreeSet::new();
    for package in packages {
        let name = package["name"].as_str().unwrap();
        assert!(seen.insert(name), "duplicate package {name}");
        checked.insert(Path::new(package["manifest_path"].as_str().unwrap()).to_owned());
        for dep in package["dependencies"].as_array().unwrap() {
            let target = dep["name"].as_str().unwrap();
            assert!(
                !(matches!(name, "localdesk-app" | "localdesk-cli") && target == "localdesk-web"),
                "forbidden dependency {name} -> {target}"
            );
            assert_ne!(
                target, "localdesk-ffi",
                "forbidden reverse dependency {name} -> {target}"
            );
            if name == "localdesk-desktop" {
                let linux = dep["target"] == r#"cfg(target_os = "linux")"#;
                let windows = dep["target"] == "cfg(windows)";
                let permitted = match target {
                    "localdesk-control" | "localdesk-session" | "localdesk-transport"
                    | "localdesk-proto" | "anyhow" | "serde" | "serde_json" | "tokio"
                    | "tracing" | "tracing-subscriber" => true,
                    "iced_tiny_skia" | "iced_runtime" | "tiny-skia" => desktop_renderer_dep(target, dep),
                    "iced" => dep["uses_default_features"] == false
                        && dep["features"].as_array().unwrap().iter().all(|f| desktop_iced_feature(f.as_str())),
                    "tray-icon" => dep["uses_default_features"] == false && (
                        (linux && dep["features"] == serde_json::json!(["ksni"])) ||
                        (windows && dep["features"] == serde_json::json!([]))),
                    "zbus" => linux,
                    "windows" => windows,
                    _ => false,
                };
                assert!(permitted, "forbidden dependency {name} -> {target}");
                continue;
            }
            if name == "localdesk-control" {
                let permitted = match target {
                    "localdesk-proto" | "localdesk-core" | "localdesk-transport" | "anyhow"
                    | "serde" | "serde_json" | "tokio" | "tracing" => true,
                    "localdesk-capture-linux" | "libc" => dep["target"] == r#"cfg(target_os = "linux")"#,
                    "localdesk-capture-windows" | "windows" => dep["target"] == "cfg(windows)",
                    _ => false,
                };
                assert!(permitted, "forbidden dependency {name} -> {target}");
                continue;
            }
            if name == "localdesk-ffi" {
                assert!(
                    matches!(
                        target,
                        "localdesk-proto"
                            | "localdesk-core"
                            | "localdesk-transport"
                            | "localdesk-session"
                            | "anyhow"
                            | "bytes"
                            | "tokio"
                            | "tracing"
                            | "uniffi"
                    ),
                    "forbidden dependency {name} -> {target}"
                );
                if target == "uniffi" {
                    assert_eq!(
                        dep["uses_default_features"], false,
                        "UniFFI default features must be disabled"
                    );
                    assert_eq!(dep["features"], serde_json::json!(["macro-scaffolding"]));
                }
                continue;
            }
            if name == "localdesk-cli" {
                let permitted = match target {
                    "localdesk-core"
                    | "localdesk-proto"
                    | "localdesk-transport"
                    | "localdesk-session"
                    | "anyhow"
                    | "clap"
                    | "serde"
                    | "serde_json"
                    | "tokio"
                    | "tracing"
                    | "tracing-subscriber" => true,
                    "localdesk-media" => dep["optional"] == true,
                    _ => false,
                };
                assert!(permitted, "forbidden dependency {name} -> {target}");
                continue;
            }
            if name == "localdesk-session" {
                assert!(
                    matches!(
                        target,
                        "localdesk-proto"
                            | "localdesk-core"
                            | "localdesk-transport"
                            | "anyhow"
                            | "bytes"
                            | "tokio"
                            | "tracing"
                    ),
                    "forbidden dependency {name} -> {target}"
                );
                continue;
            }
            if name == "localdesk-web" {
                if target == "rquickjs" {
                    assert_eq!(dep["kind"], "dev");
                    assert_eq!(dep["target"], "cfg(not(windows))");
                    engine += 1;
                    continue;
                }
                let permitted = matches!(
                    target,
                    "localdesk-proto"
                        | "localdesk-core"
                        | "localdesk-transport"
                        | "localdesk-session"
                        | "anyhow"
                        | "base64"
                        | "bytes"
                        | "clap"
                        | "rand"
                        | "serde"
                        | "serde_json"
                        | "rcgen"
                        | "rustls"
                        | "sha2"
                        | "tokio-rustls"
                        | "tokio"
                        | "tracing"
                        | "tracing-subscriber"
                );
                assert!(permitted, "forbidden dependency {name} -> {target}");
                continue;
            }
            if dep["kind"] == "dev" || !target.starts_with("localdesk-") {
                continue;
            }
            let allowed = match name {
                "localdesk-app" => {
                    target != name && target != "localdesk-cli" && expected.contains(target)
                }
                "localdesk-proto" => false,
                "localdesk-core" => target == "localdesk-proto",
                _ => matches!(target, "localdesk-proto" | "localdesk-core"),
            };
            assert!(allowed, "forbidden dependency {name} -> {target}");
        }
    }
    assert_eq!(seen, expected);
    assert_eq!(checked, manifests);

    for package in packages {
        let manifest = Path::new(package["manifest_path"].as_str().unwrap());
        let table = fs::read_to_string(manifest)
            .unwrap()
            .parse::<toml::Table>()
            .unwrap();
        assert_eq!(
            table
                .get("lints")
                .and_then(toml::Value::as_table)
                .and_then(|t| t.get("workspace"))
                .and_then(toml::Value::as_bool),
            Some(true),
            "{} must inherit workspace lints",
            manifest.display()
        );
    }
    let root_manifest = fs::read_to_string(repo().join("Cargo.toml"))
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    let renderer = fs::read_to_string(repo().join(RENDERER_PATCH).join("Cargo.toml"))
        .unwrap().parse::<toml::Table>().unwrap();
    assert!(renderer_patch_ok(&root_manifest, &renderer), "unexpected renderer patch");
    for lint in ["unsafe_op_in_unsafe_fn", "unused_must_use"] {
        assert_eq!(root_manifest["workspace"]["lints"]["rust"][lint].as_str(), Some("deny"), "missing deny for {lint}");
    }
    let clippy = root_manifest["workspace"]["lints"]["clippy"].as_table().unwrap();
    for lint in [
        "unwrap_used", "expect_used", "unreachable", "todo", "unimplemented", "dbg_macro",
        "panic", "exit", "mem_forget", "allow_attributes",
    ] {
        assert_eq!(clippy[lint].as_str(), Some("deny"), "missing deny for {lint}");
    }
    let version = root_manifest["workspace"]["package"]["version"].as_str().unwrap();
    let gradle = fs::read_to_string(repo().join("android/app/build.gradle.kts")).unwrap();
    let versions: Vec<_> = gradle.lines().map(str::trim)
        .filter(|line| line.starts_with("versionName ")).collect();
    assert_eq!(versions, [format!("versionName = \"{version}\"")], "versionName drift");
    for (path, label) in [
        ("crates/localdesk-transport/src/lib.rs", "transport"),
        ("crates/localdesk-session/src/lib.rs", "session"),
        ("crates/localdesk-web/src/lib.rs", "web"),
        ("crates/localdesk-cli/src/main.rs", "cli"),
    ] {
        assert!(
            parse(&fs::read_to_string(repo().join(path)).unwrap()).attrs.iter().any(|a|
                a.path().is_ident("forbid") && a.parse_args::<syn::Ident>().is_ok_and(|v| v == "unsafe_code")),
            "{label} must forbid unsafe code"
        );
    }

    assert_eq!(engine, 1);
    let lock = fs::read_to_string(repo().join("Cargo.lock"))
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    let mut zbus = 0;
    for pkg in lock["package"].as_array().unwrap() {
        let name = pkg["name"].as_str().unwrap();
        if name == "zbus" {
            zbus += 1;
            assert!(pkg["version"].as_str().unwrap().starts_with("5."), "expected zbus 5");
        }
        assert!(
            !["aws-lc-rs", "wtransport", "str0m", "rustls-pemfile",
              "wgpu", "naga", "gtk-sys", "webkit2gtk-sys", "webview2-com-sys"].contains(&name),
            "forbidden package {name}"
        )
    }
    assert_eq!(zbus, 1, "expected a single zbus version");
    let config = fs::read_to_string(repo().join(".cargo/config.toml"))
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    let flags = config["target"]["aarch64-linux-android"]["rustflags"]
        .as_array()
        .unwrap();
    for key in ["max-page-size", "common-page-size"] {
        let flag = format!("link-arg=-Wl,-z,{key}=16384");
        assert!(
            flags
                .windows(2)
                .any(|w| w[0].as_str() == Some("-C") && w[1].as_str() == Some(&flag)),
            "missing {flag}"
        )
    }
}

fn desktop_class_matches(entry: &str) -> bool {
    entry
        .lines()
        .skip_while(|line| *line != "[Desktop Entry]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.strip_prefix("StartupWMClass="))
        .eq([localdesk_control::icon::DESKTOP_APP_ID])
}

#[test]
fn desktop_startup_wm_class_matches_viewer() -> std::io::Result<()> {
    let entry = fs::read_to_string(repo().join("scripts/localdesk-desktop.desktop"))?;
    assert!(desktop_class_matches(&entry), "StartupWMClass mismatch");
    assert!(!desktop_class_matches(&entry.replace("StartupWMClass=", "StartupWMClass=bad-")));
    assert!(!desktop_class_matches("[Desktop Entry]\nName=LocalDesk\n"));
    Ok(())
}

#[test]
fn sdl_loop_restore_controls() {
    let scope = "app::viewer::sdl_loop";
    for call in ["window.restore()", "self.display.window_mut().r#restore()"] {
        let src = format!("fn run_sdl_inner() {{ if ready {{ {call}; }} }}");
        assert_eq!(
            fixture(scope, &src),
            ["app::viewer::sdl_loop: direct restore bypasses focus_viewer_window"]
        );
    }
    assert!(fixture(scope, "fn run_sdl_inner() { desktop.focus_window(); }").is_empty());
}

#[test]
fn architecture_rules_are_clean() {
    let r = analyze(repo());
    for &(module, _, _) in REQUIRED {
        assert!(
            r.files.values().any(|(m, _, _)| m == module),
            "missing {module}"
        )
    }
    assert!(r.bad.is_empty(), "{:?}", r.bad);
}
fn fixture(module: &str, src: &str) -> Vec<String> {
    let mut r = Report::default();
    r.items(module, &parse(src).items, Path::new("."), Path::new("."));
    r.bad
}

#[test]
fn architecture_injection_self_check() {
    let r = analyze(repo());
    let mut files = 0;
    let mut hits = 0;
    let mut toolbar_covered = false;
    for (path, (module, dir, offsets)) in r.files {
        let dep = match module.split("::").take(2).collect::<Vec<_>>().as_slice() {
            ["app", "host"] => "viewer",
            ["app", "viewer"] => "host",
            _ => continue,
        };
        files += 1;
        toolbar_covered |= module == "app::viewer::toolbar";
        let src = fs::read_to_string(&path).unwrap();
        for (position, offset) in ["head", "middle", "tail"].into_iter().zip(offsets) {
            let mut text = src.clone();
            text.insert_str(offset, &format!("\n#[cfg(not(test))] use crate::{dep};\n"));
            let mut scan = Report::default();
            scan.source(&path, &module, &dir, &text);
            let hit = scan.bad.contains(&format!("{module}: -> {dep}"));
            println!(
                "probe {} {position} {offset} {dep} {hit}",
                path.strip_prefix(repo()).unwrap().display()
            );
            hits += usize::from(hit);
        }
    }
    let total = files * 3;
    println!(
        "ARCH_INJECTION files={files} attempted={total} intercepted={hits} rate={:.1}%",
        100. * hits as f64 / total as f64
    );
    assert!(toolbar_covered, "toolbar missing from injection probes");
    assert!(files >= 25, "Host/Viewer coverage shrank to {files}");
    assert_eq!(hits, total);
}

#[test]
fn architecture_controls() {
    let viewer = "app::viewer::session";
    for code in [
        "use crate::{host as x};",
        "use crate::host::*;",
        "use super::super::{host::Thing};",
        "fn f(){super::super::host::run()}",
        "impl crate::host::T for A {}",
        "type X=quinn::Connection;",
        "m!(nested!(super :: super :: host :: T));",
        "m!(quinn::X);",
        "m!(crate ::host::run());",
        "#[cfg(not(test))] mod sub { use crate::host; }",
        "#[cfg(any(test,windows))] use crate::host;",
        "#[cfg(test)] fn t(){} use crate::host;",
        "mod normal_tests { use crate::host; }",
    ] {
        assert!(!fixture(viewer, code).is_empty(), "{code}");
    }
    for code in [
        "#[cfg(test)] mod x{ use crate::host; }",
        "#[cfg(all(windows,test))] use crate::host;",
        "mod x { #[cfg(test)] fn f(){quinn::run()} }",
        "const X:&str=\"// crate::host\"; m!(\"quinn::a\");",
        "use super::super::viewport;",
        "use self::sibling;",
        "#[cfg(test)] impl Foo { fn x(){quinn::x()} }",
        "#[cfg(test)] struct Foo(crate::host::X);",
        "fn f(){#[cfg(test)] let _=crate::host::f();}",
        "fn f(){#[cfg(test)] m!(crate::host::X);}",
    ] {
        assert!(fixture(viewer, code).is_empty(), "{code}");
    }
    let mut r = Report::default();
    for (scope, src) in [
        ("app::alpha", "use crate::beta;"),
        ("app::beta", "use super::alpha;"),
    ] {
        r.items(scope, &parse(src).items, repo(), repo());
    }
    r.cycles();
    assert_eq!(r.bad.len(), 1);
}
#[test]
fn structure_controls() {
    for &(from, to) in EDGES {
        let scope = format!("app::{from}");
        let errors = fixture(&scope, &format!("use crate::{to};"));
        assert!(!errors.is_empty());
        if from == "cuda_gl" {
            println!("rejected {errors:?}");
        }
        assert!(fixture(&scope, "use crate::other;").is_empty());
    }
    let long = format!("fn run_sdl_inner(){{{}}}", "\n".repeat(401));
    let many = format!("struct ViewerUiShared({});", "u8,".repeat(14));
    let too_many = format!(
        "struct VideoReorderBuffer{{recovery:RecoveryPhase,{}}}",
        (0..10).map(|i| format!("x{i}:u8,")).collect::<String>()
    );
    for (scope, src) in [
        ("app::viewport", "use crate::x;"),
        ("app::viewer", "struct VideoReorderBuffer;"),
        ("app::viewer::session", "fn f(){PliRequest::UserKey;}"),
        ("session::receive", "use PliRequest::UserShortcut;"),
        ("app::host::telemetry", "fn f(){tokio::spawn(x)}"),
        ("app::host::delivery", "struct D{pub keyframe:bool}"),
        ("app::host::delivery", "struct D{keyframe:AtomicBool}"),
        ("app::viewer::telemetry", "struct AtomicConnState;"),
        ("app::viewer::telemetry", "enum ConnState{}"),
        ("app::viewer", many.as_str()),
        ("app::viewer", long.as_str()),
        ("web", "fn scan_annex_b(){}"),
        ("ffi", "fn scan_annex_b(){}"),
        ("ffi", "m!(fn scan_annex_b(){});"),
        ("ffi", "unsafe trait T{}"),
        ("ffi", "unsafe impl T for A{}"),
        ("ffi", "fn f(){ unsafe{} }"),
        ("ffi", "unsafe fn f(){}"),
        ("session::reorder::inner", "const MAX_PLI_ATTEMPTS:u8=1;"),
        (
            "session::reorder::inner",
            "struct VideoReorderBuffer{recovery:bool}",
        ),
        ("session::reorder::inner", too_many.as_str()),
    ] {
        let errors = fixture(scope, src);
        assert!(!errors.is_empty(), "{src}");
        if src == long || src == many {
            println!("rejected {errors:?}");
        }
        assert!(fixture(scope, &format!("#[cfg(test)] mod mock {{ {src} }}")).is_empty());
    }
    for id in TELEMETRY {
        assert!(!fixture("app::host::telemetry", &format!("use x::{id};")).is_empty())
    }
    for id in UI {
        assert!(!fixture(
            "app::viewer",
            &format!("struct ViewerUiShared{{{id}:bool}}")
        )
        .is_empty())
    }
    for id in FLAT {
        assert!(!fixture(
            "session::reorder::inner",
            &format!("struct VideoReorderBuffer{{recovery:RecoveryPhase,{id}:bool}}")
        )
        .is_empty())
    }
    assert!(fixture(
        "session::reorder",
        "enum RecoveryPhase{} struct VideoReorderBuffer{recovery:RecoveryPhase}"
    )
    .is_empty());
    for wrong_kind in [
        "struct RecoveryPhase; struct VideoReorderBuffer{recovery: RecoveryPhase}",
        "enum RecoveryPhase{} fn f(){struct VideoReorderBuffer{recovery: RecoveryPhase}}",
    ] {
        assert!(
            !fixture("session::reorder", wrong_kind).is_empty(),
            "{wrong_kind}"
        );
    }
    for &(owner, _, _) in REQUIRED {
        assert!(!fixture(owner, "").is_empty())
    }
}

fn desktop_renderer_dep(name: &str, dep: &serde_json::Value) -> bool {
    match name {
        "iced_runtime" => dep["kind"] == "dev",
        "tiny-skia" => dep["kind"] == "dev" && dep["uses_default_features"] == false
            && dep["features"] == serde_json::json!(["std", "simd"]),
        "iced_tiny_skia" => dep["uses_default_features"] == false
            && dep["features"] == serde_json::json!(["geometry"]),
        _ => false,
    }
}

#[test]
fn desktop_tiny_skia_is_dev_only() {
    let permitted = |kind: Option<&str>, defaults: bool, features: &[&str]| {
        desktop_renderer_dep("tiny-skia", &serde_json::json!({
            "kind": kind, "uses_default_features": defaults, "features": features,
        }))
    };
    let dev = Some("dev");
    let exact = &["std", "simd"];
    assert!(permitted(dev, false, exact));
    for kind in [None, Some("normal"), Some("build")] {
        assert!(!permitted(kind, false, exact));
    }
    assert!(!permitted(dev, true, exact));
    assert!(!permitted(dev, false, &["std"]));
    assert!(!permitted(dev, false, &["std", "simd", "png-format"]));
}

#[test]
fn desktop_quad_shadow_controls() {
    let scan = |src: &str| fixture("desktop::components", src);
    for bad in [
        "use iced::Shadow;",
        "fn f(){ let _ = iced::Shadow { color: c, offset: v, blur_radius: 4.0 }; }",
        "fn f(){ let _ = Shadow::default(); }",
        "fn f(mut s: container::Style){ s.shadow = x; }",
        "fn f(s: container::Style){ let _ = s.shadow(x); }",
        "fn f(){ let _ = container::Style { shadow: make_shadow(), ..Default::default() }; }",
        "fn f(t: &Theme, s: scrollable::Status){ let _ = scrollable::default(t, s); }",
        "fn f(){ s.shadow.color.a = 1.0; }",
        "fn f(){ let _ = Style { shadow, ..other }; }",
        "fn f(){ row![s.shadow(x)]; }",
        "use iced::widget::scrollable::default as style;",
    ] {
        assert!(!scan(bad).is_empty(), "accepted {bad}");
        assert!(scan(&format!("#[cfg(test)] mod tests {{ {bad} }}")).is_empty());
    }
    assert!(scan("fn f(){ let _ = AutoScroll { shadow: Default::default(), ..rest }; }").is_empty());
}

#[test]
fn desktop_iced_geometry_only() {
    let permitted = |default: bool, features: &[&str]| {
        desktop_renderer_dep("iced_tiny_skia", &serde_json::json!({
            "uses_default_features": default, "features": features,
        }))
    };
    assert!(permitted(false, &["geometry"]));
    assert!(!permitted(true, &["geometry"]));
    assert!(!permitted(false, &[]));
    for feature in ["svg", "image", "default", "wgpu", "canvas", "qr_code"] {
        assert!(!permitted(false, &[feature]));
        assert!(!permitted(false, &["geometry", feature]));
    }
}

#[test]
fn desktop_iced_runtime_is_dev_only() {
    let permitted = |dep: &serde_json::Value| desktop_renderer_dep("iced_runtime", dep);
    assert!(permitted(&serde_json::json!({"kind": "dev"})));
    for dep in [
        serde_json::json!({"kind": null}),
        serde_json::json!({"kind": "normal"}),
        serde_json::json!({"kind": "build"}),
        serde_json::json!({}),
    ] {
        assert!(!permitted(&dep), "{dep}");
    }
}

fn desktop_iced_feature(feature: Option<&str>) -> bool {
    matches!(feature, Some("tiny-skia" | "tokio" | "wayland" | "x11" | "crisp"
        | "linux-theme-detection" | "thread-pool" | "advanced"))
}

#[test]
fn desktop_iced_forbidden_feature_injections() {
    assert!(desktop_iced_feature(Some("advanced")));
    for feature in ["wgpu", "image", "qr_code", "svg", "canvas", "default"] {
        assert!(!desktop_iced_feature(Some(feature)), "{feature}");
    }
}

#[test]
fn desktop_controls() {
    for src in [
        r#"fn f(){ cmd.arg("--token"); }"#,
        r##"fn f(){ vec![r#"--token"#]; }"##,
        "use localdesk_media as media;",
        "fn f(){ sdl2::init(); }",
    ] {
        assert!(!fixture("desktop::launcher", src).is_empty(), "{src}");
    }
    assert!(fixture("desktop", r#"#[cfg(test)] fn t(){f("--token")} fn f(){ g("--token-stdin") }"#).is_empty());
}


#[test]
fn pairing_boundary_controls() {
    for (module, src, violation) in [
        ("app::host", "fn f(){h.accept_incoming();}", "unbounded accept_incoming"),
        ("transport", "fn f(){token != self.current_pairing_token()}", "direct pairing token comparison"),
        ("transport", "fn f(){self.current_pairing_token() == token}", "direct pairing token comparison"),
        ("transport", "impl H {fn complete_handshake(){self.verify_token()}}", "missing constant_time_eq"),
        ("transport", "impl H {fn accept_admitted(){self.refuse()}}", "missing try_acquire_owned"),
    ] {
        assert!(fixture(module, src).iter().any(|s| s.ends_with(violation)), "{src}");
    }
}

#[test]
fn abr_sim_is_wired_into_host_tests() {
    let host = repo().join("crates/localdesk-app/src/host");
    let sim = repo().join("crates/abr_sim.rs").canonicalize().unwrap();
    let tests = parse(&fs::read_to_string(host.join("tests.rs")).unwrap());
    let linked = tests.items.iter().any(|item| {
        let Item::Mod(module) = item else { return false };
        if module.ident != "abr_sim" || module.content.is_some() {
            return false;
        }
        // The parent module is already test-only. Conditional compilation
        // here could quietly disconnect the gate from the workspace suite.
        if module.attrs.iter().any(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr")) {
            return false;
        }
        module.attrs.iter().any(|a| {
            if !a.path().is_ident("path") {
                return false;
            }
            let Meta::NameValue(path) = &a.meta else { return false };
            let syn::Expr::Lit(value) = &path.value else { return false };
            let syn::Lit::Str(lit) = &value.lit else { return false };
            host.join(lit.value()).canonicalize().is_ok_and(|p| p == sim)
        })
    });
    assert!(linked, "missing host/tests.rs -> crates/abr_sim.rs");
    let file = parse(&fs::read_to_string(sim).unwrap());
    let names: BTreeSet<_> = file.items.iter().filter_map(|item| {
        let Item::Fn(f) = item else { return None };
        let test = f.attrs.iter().any(|a| a.path().is_ident("test"));
        let skipped = f.attrs.iter().any(|a| a.path().is_ident("ignore") || a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"));
        (test && !skipped).then(|| f.sig.ident.to_string())
    }).collect();
    for name in [
        "clean_lan", "wifi_jitter_and_power_save", "step_down_and_recovery",
        "transient_stall_burst", "saturated_uplink", "static_to_scroll_and_monitor_switch_idr",
        "baseline_rtt_shift", "adversarial_stuck_high_controller_fails_congestion_gate",
        "adversarial_hair_trigger_controller_fails_jitter_stability_gate",
        "adversarial_stuck_floor_controller_fails_recovery_gate",
    ] {
        assert!(names.contains(name), "missing abr_sim test {name}");
    }
}

fn has_cfg_test(attrs: &[Attribute]) -> bool {
    let mut cfg = attrs.iter().filter(|a| a.path().is_ident("cfg"));
    cfg.next().is_some_and(|a| a.parse_args::<syn::Ident>().is_ok_and(|id| id == "test"))
        && cfg.next().is_none()
}

fn has_test_attribute(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "test")
    })
}

fn path_attribute(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        if !attr.path().is_ident("path") {
            return None;
        }
        let Meta::NameValue(value) = &attr.meta else { return None };
        let syn::Expr::Lit(expr) = &value.value else { return None };
        let syn::Lit::Str(path) = &expr.lit else { return None };
        Some(path.value())
    })
}

#[test]
fn shared_pbt_is_wired_into_every_workspace_crate() {
    let crates = [
        "localdesk-app",
        "localdesk-capture-linux",
        "localdesk-capture-windows",
        "localdesk-cli",
        "localdesk-control",
        "localdesk-core",
        "localdesk-desktop",
        "localdesk-ffi",
        "localdesk-media",
        "localdesk-proto",
        "localdesk-session",
        "localdesk-transport",
        "localdesk-web",
    ];
    for name in crates {
        let root = repo().join("crates").join(name).join("src");
        let path = if root.join("lib.rs").is_file() {
            root.join("lib.rs")
        } else {
            root.join("main.rs")
        };
        let file = parse(&fs::read_to_string(&path).unwrap());
        let module = file.items.iter().find_map(|item| match item {
            Item::Mod(module) if module.ident == "pbt" && module.content.is_none() => Some(module),
            _ => None,
        });
        let module = module.unwrap_or_else(|| panic!("{name} is missing pbt.rs wiring"));
        assert_eq!(path_attribute(&module.attrs).as_deref(), Some("../../pbt.rs"), "{name}");
        assert!(has_cfg_test(&module.attrs), "{name} pbt module must be test-only");
        assert!(
            !module.attrs.iter().any(|attr| attr.path().is_ident("cfg_attr")),
            "{name} pbt wiring must not be conditionally disconnected"
        );
    }
    let scan = scan_all_source_gates(repo());
    assert!(scan.pbt_bad.is_empty(), "pbt tests are conditionally skipped: {:?}", scan.pbt_bad);
}

#[test]
fn recovery_sim_is_wired_into_both_delivery_hosts() {
    for (relative, module_name, expected_path) in [
        ("crates/localdesk-ffi/src/delivery.rs", "FfiVideoSink", "../../recovery_sim.rs"),
        ("crates/localdesk-web/src/bridge/video.rs", "VideoSink", "../../../recovery_sim.rs"),
    ] {
        let path = repo().join(relative);
        let file = parse(&fs::read_to_string(&path).unwrap());
        let module = file.items.iter().find_map(|item| match item {
            Item::Mod(module) if module.ident == "recovery_sim" && module.content.is_none() => Some(module),
            _ => None,
        });
        let module = module.unwrap_or_else(|| panic!("{relative} is missing recovery_sim wiring"));
        assert_eq!(path_attribute(&module.attrs).as_deref(), Some(expected_path), "{relative}");
        assert!(has_cfg_test(&module.attrs), "{relative} recovery_sim must be test-only");
        assert!(
            !module.attrs.iter().any(|attr| attr.path().is_ident("cfg_attr")),
            "{relative} recovery_sim wiring must not be conditionally disconnected"
        );
        let required = [
            "recovery_simulation",
            "mailbox_release_bursts",
            "mailbox_same_config",
            "mailbox_pending_config",
            "mailbox_changed_config",
            "mailbox_overflow_idr",
        ];
        for name in required {
            let function = file.items.iter().find_map(|item| match item {
                Item::Fn(function) if function.sig.ident == name => Some(function),
                _ => None,
            });
            let function = function.unwrap_or_else(|| panic!("{relative} missing {name}"));
            assert!(has_test_attribute(&function.attrs), "{relative}::{name}");
            assert!(
                !function.attrs.iter().any(|attr| {
                    attr.path().is_ident("ignore")
                        || attr.path().is_ident("cfg")
                        || attr.path().is_ident("cfg_attr")
                }),
                "{relative}::{name} is conditionally skipped"
            );
        }
        assert!(file.items.iter().any(|item| matches!(item, Item::Impl(i)
            if matches!(i.self_ty.as_ref(), syn::Type::Path(p) if p.path.is_ident(module_name))
                && i.trait_.as_ref().is_some_and(|(_, p, _)| p.segments.last().is_some_and(|s| s.ident == "Consumer"))
        )), "{relative} no consumer implementation");
    }
}

#[test]
fn global_ignore_and_lint_override_gates_have_negative_fixtures() {
    let scan = scan_all_source_gates(repo());
    assert!(scan.bad.is_empty(), "global source gate failures: {:?}", scan.bad);
    assert!(
        fixture("app::fixture", "#[allow(clippy::panic)] fn f(){}").iter().any(|error| error.contains("production lint override")),
        "allowing a core safety lint must be rejected"
    );
    assert!(
        fixture("app::fixture", "#[expect(clippy::unwrap_used, reason=\"x\")] fn f(){}").iter().any(|error| error.contains("production lint override")),
        "expecting a core safety lint must be rejected"
    );
    let mut no_reason = GlobalGateScan::default();
    no_reason.visit_file(&parse("#[ignore] fn skipped(){}"));
    assert!(no_reason.bad.iter().any(|error| error.contains("requires a reason")));
    let mut bad_reason = GlobalGateScan::default();
    bad_reason.visit_file(&parse("#[ignore = \"skip\"] fn skipped(){}"));
    assert!(bad_reason.bad.iter().any(|error| error.contains("not allowlisted")));
    let mut allowed = GlobalGateScan::default();
    allowed.visit_file(&parse("#[ignore = \"benchmark: profile\"] fn benchmark(){}"));
    assert!(allowed.bad.is_empty());
}

#[test]
fn platform_and_safety_boundaries() {
    for (scope, bad, good) in [
        ("media::gpu_driver", "fn f(){LoadLibraryA(x);}", "fn f(){LoadLibraryExA(x, y, LOAD_LIBRARY_SEARCH_SYSTEM32);}"),
        ("desktop", "fn f(){win::LoadLibraryW(x);}", "fn f(){LoadLibraryExW(x, y, LOAD_LIBRARY_SEARCH_SYSTEM32);}"),
        ("transport::fixture", "impl QuicHost { fn accept_incoming(){} }", "impl QuicHost { fn accept_admitted(){} }"),
        ("app::cuda_gl", "#[cfg(any(test, windows))] mod scaling {}", "#[cfg(all(test, windows))] mod scaling {}"),
        ("capture-windows::display_mode::gdi", "fn f(){apply(CDS_UPDATEREGISTRY)}", "fn f(){apply(TEMPORARY_FLAGS)}"),
        ("capture-windows::display_mode", "const TEMPORARY_FLAGS:u32=1;", "const TEMPORARY_FLAGS:u32=0;"),
        ("control::ipc::unix", "impl H {pub fn bind(e:E,uid:u32){}}", "impl H {pub(super) fn bind(e:E,uid:u32){}}"),
        ("app::fixture", "#[cfg_attr(windows,allow(clippy::panic))] fn f(){}", "#[cfg_attr(windows,expect(dead_code))] fn f(){}"),
    ] {
        assert!(!fixture(scope,bad).is_empty(), "accepted {bad}");
        assert!(fixture(scope,good).is_empty(), "rejected {good}");
    }
    for bad in ["#[cfg(not(test))] mod m;", "#[cfg(all(test,windows))] mod m;", "#[cfg(test)] #[cfg(windows)] mod m;"] {
        assert!(!has_cfg_test(parse(bad).items[0].attrs()));
    }
}
