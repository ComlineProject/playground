//! The Comline playground's compile core — the same `comline-core` +
//! `comline-codegen` the CLI uses and the same analysis the language server
//! uses, behind a small `wasm-bindgen` surface.
//!
//! Multi-file: the editor holds a set of virtual schema files. A file's name
//! (minus a schema extension, split on `/`) is its namespace, so `use
//! other::Thing` resolves *across* files the same way `comline build` resolves
//! it inside a package.
//!
//! - [`compile_project`]  — parse + freeze every file with cross-file `use`
//!   resolution, then per-file diagnostics, which are `comline-lsp`'s for the
//!   same package, and per-file IR.
//! - [`generate_project`] — the whole set's frozen IR → generated files.
//! - [`describe_project`] — the frozen IR as a machine-readable protocol
//!   description (namespace, `ir_hash`, functions, errors, types) for the
//!   simulation to drive.
//! - [`semantic_tokens`] / [`hover`] / [`completions`] — the LSP handlers, run
//!   against the active file in the whole package (std included), so
//!   highlighting / hover / autocomplete match `comline-lsp`.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

use comline_core::package::build::PackageSources;
use comline_core::package::config::ir::context::ProjectContext;
use comline_core::package::config::ir::interpreter::ProjectInterpreter;
use comline_core::schema::idl::annotations::{EnvelopeValue, IMPLICIT_ENVELOPE};
use comline_core::schema::idl::constants::SCHEMA_EXTENSION;
use comline_core::schema::idl::grammar::Declaration;
use comline_core::schema::ir::compiler::interpreter::incremental::IncrementalInterpreter;
use comline_core::schema::ir::context::SchemaContext;
use comline_core::schema::ir::frozen::schema_ir_hash;
use comline_core::schema::ir::frozen::types::{PrimitiveType, TypeRef as FrozenType};
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use comline_core::schema::ir::frozen::unit_items;
use comline_core::utils::codemap::CodeMap;

use comline_codegen::config::{self, ComlineToml, DeclaredLang, Overrides};
use comline_codegen::protocol::{
    self, Description, FileOut, LanguageInfo, Provenance, Request, Response,
};
use comline_codegen::request::{self, PackageVersion};
use comline_codegen::{GenerateRequest, Registry};

use comline_core::schema::ir::package_wire::apply_package_wire;
use comline_language_server::analysis::diagnostics::{
    generate_diagnostics, project_diagnostics_with,
};
use comline_language_server::analysis::names::Names;
use comline_language_server::analysis::project::Project;
use comline_language_server::analysis::source::SourceFile;
use comline_language_server::analysis::stdlib;
use comline_language_server::handlers::{completion, hovers::ids as hover_h, semantic_tokens};
use comline_language_server::parser;

use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range, Url};

/// Minimal package config — enough for `ProjectInterpreter` to hand back a
/// `ProjectContext` we can push schema contexts onto. Generation targets are
/// chosen in the UI, not here.
///
/// It states no `wire`, so the playground's package takes core's defaults,
/// `comline.call@3` and `comline.handshake@2`. `comline.handshake@2` identifies a
/// package by its `id`, which `comline build` writes into a real package's
/// config.idp; the playground has no disk to write one to, so every
/// playground package shares this fixed one ([`PACKAGE_ID`]). A fixed id
/// keeps the generated code the same from one visit to the next.
const CONGREGATION: &str = concat!(
    "congregation playground\nid = \"",
    "706c617967726f756e64000000000000",
    "\"\nspecification_version = 1\n"
);

/// The id every playground package has: "playground" in ASCII, as hex,
/// padded to the 32 hex digits a package id takes. See [`CONGREGATION`].
pub const PACKAGE_ID: &str = "706c617967726f756e64000000000000";

/// The version a playground package's facts are of: a first version's, as
/// it has no history. Its numbers are provisional, as a first build's are
/// until `comline release`.
const PACKAGE_VERSION: &str = "0.1.0";

fn uri() -> Url {
    Url::parse("file:///playground.ids").expect("static uri")
}

/// Where the language server's view of the package ([`package_view`]) has
/// the virtual file `path`: under the `src/` of the package whose
/// `config.idp` is [`CONGREGATION`], so the namespace it reads off the path
/// is the one [`namespace_segments`] gives.
fn schema_uri(path: &str) -> Url {
    let namespace = namespace_segments(path).join("/");
    Url::parse(&format!(
        "file:///playground/src/{namespace}.{SCHEMA_EXTENSION}"
    ))
    .unwrap_or_else(|_| uri())
}

/// The package as `comline-lsp` hands it to its analysis: its files,
/// [`CONGREGATION`] as its `config.idp`, and std.
fn package_view(files: &[FileInput]) -> Vec<SourceFile> {
    let mut view: Vec<SourceFile> = files
        .iter()
        .map(|f| SourceFile::local(schema_uri(&f.path), f.source.clone()))
        .collect();
    view.push(SourceFile::local(
        Url::parse("file:///playground/config.idp").expect("static uri"),
        CONGREGATION.to_string(),
    ));
    view.extend(stdlib::files(&stdlib::root()));
    view
}

/// The file `active_path` of [`package_view`], and every other file there,
/// as the language server's handlers take them.
fn active_in_package(
    files: &[FileInput],
    active_path: &str,
) -> Option<(SourceFile, Vec<SourceFile>)> {
    files.iter().find(|f| f.path == active_path)?;
    let active = schema_uri(active_path);
    let (here, others): (Vec<SourceFile>, Vec<SourceFile>) = package_view(files)
        .into_iter()
        .partition(|f| f.uri == active);
    Some((here.into_iter().next()?, others))
}

/// Each file's diagnostics as `comline-lsp` publishes them for the same
/// package: a file that parses gets the project's (core's validation, the
/// imports it can't see from one file, settings, bounds, what the edition
/// deprecates, the connection), one that doesn't its parse errors.
fn editor_diagnostics(files: &[FileInput]) -> Vec<Vec<Diagnostic>> {
    let view = package_view(files);
    let project = Project::new(view.iter());
    let names = Names::of(&project);
    files
        .iter()
        .zip(&view)
        .map(|(f, file)| match project.index_of(&file.uri) {
            Some(index) => project_diagnostics_with(&project, &names, index),
            None => parser::parse(&f.source)
                .map(|parsed| generate_diagnostics(&f.source, &parsed.errors))
                .unwrap_or_default(),
        })
        .collect()
}

#[wasm_bindgen(start)]
pub fn start() {
    console_error_panic_hook::set_once();
}

// ── multi-file compile ───────────────────────────────────────────────────

#[derive(Deserialize)]
struct FileInput {
    /// Virtual file name, e.g. `chat.ids`. Its stem, split on `/`, is the
    /// namespace `use` statements in other files resolve against.
    path: String,
    source: String,
}

#[derive(Serialize)]
struct FileReport {
    path: String,
    /// `::`-joined namespace derived from `path`.
    namespace: String,
    ok: bool,
    /// `lsp-types` diagnostics (line/character ranges) for this file.
    diagnostics: Vec<Diagnostic>,
    /// Debug rendering of this file's frozen units — `None` while it does not
    /// parse.
    ir: Option<String>,
    units: usize,
}

#[derive(Serialize)]
struct CompileProjectResult {
    files: Vec<FileReport>,
}

/// Parse and freeze every file as one package: cross-file `use` resolves, and
/// each file gets its own diagnostics and IR. `files` is `[{ path, source }]`.
#[wasm_bindgen]
pub fn compile_project(files: JsValue) -> JsValue {
    let files: Vec<FileInput> = match serde_wasm_bindgen::from_value(files) {
        Ok(f) => f,
        Err(e) => {
            return to_js(&CompileProjectResult {
                files: vec![FileReport {
                    path: "<input>".into(),
                    namespace: String::new(),
                    ok: false,
                    diagnostics: vec![plain_error(format!("bad file list: {e}"))],
                    ir: None,
                    units: 0,
                }],
            })
        }
    };
    to_js(&interpret_project(&files))
}

#[derive(Serialize)]
struct GeneratedFile {
    path: String,
    contents: String,
}

#[derive(Serialize)]
struct GenerateResult {
    files: Vec<GeneratedFile>,
    error: Option<String>,
}

/// Freeze the whole file set and run a target generator over it. `target` is
/// `"rust"` / `"typescript"`; `mode` is `"code"` or `"lib"`.
#[wasm_bindgen]
pub fn generate_project(files: JsValue, target: &str, mode: &str) -> JsValue {
    let req = match generate_request(files, target, mode) {
        Ok(req) => req,
        Err(error) => {
            return to_js(&GenerateResult {
                files: vec![],
                error: Some(error),
            })
        }
    };

    to_js(&match generate(&req) {
        Ok(files) => GenerateResult {
            files: files
                .into_iter()
                .map(|f| GeneratedFile {
                    path: f.path.to_string_lossy().into_owned(),
                    contents: f.contents,
                })
                .collect(),
            error: None,
        },
        Err(error) => GenerateResult {
            files: vec![],
            error: Some(error),
        },
    })
}

#[derive(Serialize)]
struct EncodedRequest {
    /// The CBOR-encoded `Request`, for a generator's stdin. Absent on error.
    #[serde(with = "serde_bytes_opt")]
    request: Option<Vec<u8>>,
    error: Option<String>,
}

/// `Option<Vec<u8>>` as a `Uint8Array` (or `null`), not an array of numbers.
mod serde_bytes_opt {
    pub fn serialize<S: serde::Serializer>(
        bytes: &Option<Vec<u8>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match bytes {
            Some(bytes) => s.serialize_bytes(bytes),
            None => s.serialize_none(),
        }
    }
}

/// The request [`generate_project`] hands the linked generator, encoded for
/// an external one: a generator protocol `Request` as one CBOR document,
/// what a generator reads from stdin. `{ request: Uint8Array, error: null }`,
/// or `{ request: null, error }`.
#[wasm_bindgen]
pub fn encode_request(files: JsValue, target: &str, mode: &str) -> JsValue {
    let encoded = generate_request(files, target, mode).and_then(|req| {
        protocol::encode(&Request::generate(req))
            .map_err(|e| format!("the request doesn't encode: {e}"))
    });
    to_js(&match encoded {
        Ok(request) => EncodedRequest {
            request: Some(request),
            error: None,
        },
        Err(error) => EncodedRequest {
            request: None,
            error: Some(error),
        },
    })
}

/// An external generator's stdout, decoded into what [`generate_project`]
/// returns: `{ files, error }`. Checked as the CLI checks it
/// ([`protocol::generated_files`]): an error response, a description, a bad
/// path or too much output is refused whole, with nothing in `files`.
#[wasm_bindgen]
pub fn decode_response(bytes: &[u8]) -> JsValue {
    let result = match checked_files(bytes) {
        Ok(files) => GenerateResult {
            files: files
                .into_iter()
                .map(|f| GeneratedFile {
                    contents: String::from_utf8_lossy(&f.contents).into_owned(),
                    path: f.path,
                })
                .collect(),
            error: None,
        },
        Err(error) => GenerateResult {
            files: vec![],
            error: Some(error),
        },
    };
    to_js(&result)
}

/// The generator protocol version this playground speaks: the CLI's.
#[wasm_bindgen]
pub fn protocol_version() -> u32 {
    protocol::PROTOCOL_VERSION
}

/// The IR format this playground's `comline-core` freezes, and so what a
/// request carries.
#[wasm_bindgen]
pub fn ir_format() -> u32 {
    protocol::IR_FORMAT
}

/// A `Describe` request, encoded for a generator's stdin: what the CLI asks
/// a generator before anything else.
#[wasm_bindgen]
pub fn encode_describe() -> Result<Vec<u8>, String> {
    protocol::encode(&Request::describe()).map_err(|e| format!("the request doesn't encode: {e}"))
}

#[derive(Serialize)]
struct CheckedDescription {
    /// The language the generator offers for `target`, as it describes it.
    /// Absent on error.
    language: Option<String>,
    /// The floor of the entry picked for the target's version.
    floor: Option<String>,
    error: Option<String>,
}

/// A generator's answer to [`encode_describe`], checked as the CLI checks
/// it ([`protocol::check_description`], then [`protocol::select`]) against
/// what this playground would ask for `target`: the protocol version, the
/// IR format, and the target's language and version. `name` is the
/// generator's, for messages (`x.wasm`). `{ language, floor, error: null }`,
/// or `{ language: null, floor: null, error }`.
#[wasm_bindgen]
pub fn check_description(bytes: &[u8], name: &str, target: &str) -> JsValue {
    to_js(&match checked_description(bytes, name, target) {
        Ok(info) => CheckedDescription {
            language: Some(info.id.clone()),
            floor: Some(info.versions.floor.clone()),
            error: None,
        },
        Err(error) => CheckedDescription {
            language: None,
            floor: None,
            error: Some(error),
        },
    })
}

fn checked_description(bytes: &[u8], name: &str, target: &str) -> Result<LanguageInfo, String> {
    let description = match protocol::decode::<Response>(bytes) {
        Ok(Response::Describe(d)) => d,
        Ok(Response::Error { message }) => {
            return Err(format!(
                "generator `{name}` refused to describe itself: {message}"
            ))
        }
        Ok(Response::Generate(_) | Response::Render(_)) => {
            return Err(format!(
                "generator `{name}` answered `Describe` with generated files"
            ))
        }
        Err(e) => {
            return Err(format!(
                "generator `{name}` answered with something that isn't a protocol response: {e}"
            ))
        }
    };
    protocol::check_description(name, &description)?;
    let (language, version) = target_language(target)?;
    protocol::select(name, &description, language, version).cloned()
}

/// The language and version the playground generates `target` for: the
/// linked generator's own version.
fn target_language(target: &str) -> Result<(&'static str, &'static str), String> {
    match target {
        "rust" | "rs" => Ok(("rust", comline_codegen_rust::LANG_VERSION)),
        "typescript" | "ts" => Ok(("typescript", comline_codegen_typescript::LANG_VERSION)),
        other => Err(format!("unknown target `{other}`")),
    }
}

/// The generators this playground has: the CLI's built-ins, each
/// registering itself as it does in the CLI.
fn generator_registry() -> Registry {
    let mut registry = Registry::new();
    comline_codegen_rust::register(&mut registry);
    comline_codegen_typescript::register(&mut registry);
    registry
}

/// What the linked generator for `req`'s target generates from it, picked
/// as `comline generation` picks a built-in.
fn generate(req: &GenerateRequest) -> Result<Vec<comline_codegen::GeneratedFile>, String> {
    let resolved = generator_registry()
        .resolve(&req.target.language, &req.target.version)
        .map_err(|e| e.to_string())?;
    (resolved.generator.generate)(req).map_err(|e| e.to_string())
}

/// The files in an encoded response from an external generator, after the
/// CLI's checks.
fn checked_files(bytes: &[u8]) -> Result<Vec<FileOut>, String> {
    let who = "the generator";
    let response = protocol::decode::<Response>(bytes)
        .map_err(|e| format!("{who}'s response doesn't decode: {e}"))?;
    protocol::generated_files(who, response).map(|generated| generated.files)
}

/// The request for `target` and `mode` over the whole file set, with its
/// wire filled the way `comline generation` fills it: the official
/// mappings, then what the playground's package declares (nothing: its
/// packages are in memory, and core refuses `wire.declares` there), with no
/// `comline.toml` overrides.
fn generate_request(files: JsValue, target: &str, mode: &str) -> Result<GenerateRequest, String> {
    let files: Vec<FileInput> =
        serde_wasm_bindgen::from_value(files).map_err(|e| format!("bad file list: {e}"))?;
    request_for(&files, target, mode)
}

/// [`generate_request`], over files already read.
fn request_for(files: &[FileInput], target: &str, mode: &str) -> Result<GenerateRequest, String> {
    request_from(&build(files)?, target, mode)
}

/// The package as `comline build` compiles it, from memory
/// ([`PackageSources`]): [`CONGREGATION`] as its `config.idp`, each file in
/// its namespace, and the std schemas they use. The build's error when it
/// wouldn't build, as `comline generation` refuses to generate then.
fn build(files: &[FileInput]) -> Result<ProjectContext, String> {
    files
        .iter()
        .fold(PackageSources::new().config(CONGREGATION), |sources, f| {
            sources.schema(namespace_segments(&f.path), f.source.clone())
        })
        .compile()
        .map_err(|e| format!("the package doesn't build: {e}"))
}

/// What `comline generation` reads off a compile: every compiled schema by
/// its namespace (`a::b`), and which package each came from. The pipeline's
/// `live_schemas` and `live_provenance`, which are native only.
fn compiled(
    context: &ProjectContext,
) -> (Vec<(String, Vec<FrozenUnit>)>, BTreeMap<String, Provenance>) {
    let mut schemas = Vec::new();
    let mut provenance = BTreeMap::new();
    for schema in &context.schema_contexts {
        let schema = schema.borrow();
        let namespace = schema.namespace_joined();
        provenance.insert(namespace.clone(), schema.provenance.clone().into());
        let units = schema.frozen_schema.borrow().clone();
        if let Some(units) = units {
            schemas.push((namespace, units));
        }
    }
    (schemas, provenance)
}

/// The request for `target` and `mode` over the package `context` built.
///
/// Built as `comline generation` builds it ([`request::request`]), for a
/// target with `comline.toml`'s defaults: the playground has no
/// `comline.toml`, so only the mode is chosen, and std is generated inline
/// (there are no dependency bindings to reference in the browser). Its wire
/// is filled the way `comline generation` fills it: the official mappings,
/// then what the package declares (nothing: core refuses `wire.declares`
/// in a package in memory).
fn request_from(
    context: &ProjectContext,
    target: &str,
    mode: &str,
) -> Result<GenerateRequest, String> {
    let (schemas, provenance) = compiled(context);
    if !provenance.values().any(|p| *p == Provenance::Own) {
        return Err("there's no schema to generate from".to_string());
    }

    // The generator's own version, named by the generator rather than
    // restated here.
    let (language, version) = target_language(target)?;
    let declared_languages = [DeclaredLang {
        language: language.to_string(),
        lang_version: version.to_string(),
    }];
    let overrides = Overrides {
        mode: Some(if mode == "lib" { "lib" } else { "code" }),
        external_std: Some(false),
        ..Overrides::default()
    };
    let target = config::resolve(
        &ComlineToml::default(),
        &declared_languages,
        Path::new(""),
        &overrides,
    )
    .map_err(|e| e.to_string())?
    .remove(0);

    let config = context.config_frozen.as_deref().unwrap_or_default();
    let declared_wire = request::wire_declarations(config);
    let dependencies = request::dependency_names(&provenance);
    let package = PackageVersion {
        name: "playground",
        version: PACKAGE_VERSION,
        schemas: &schemas,
        provenance: &provenance,
        dependencies: &dependencies,
        config,
        declared_wire: &declared_wire,
    };
    let mut req =
        request::request(&package, &target, BTreeMap::new()).map_err(|e| e.to_string())?;
    // Wire numbers and the rest of `comline.handshake@2`'s facts, for a package that
    // needs them (the default one does). `comline generation` reads them from
    // the package's history; a playground package has none, so they're a
    // first version's.
    if comline_codegen::facts::needed_in(&req) {
        req.facts = Some(first_facts(context)?);
    }
    Ok(req)
}

/// The facts of the playground's package as its first build would record
/// them: every line and "since" at [`PACKAGE_VERSION`], numbers in
/// declaration order. `context` is the one [`build`] compiled.
fn first_facts(context: &ProjectContext) -> Result<comline_codegen::facts::PackageFacts, String> {
    let facts = comline_core::compat::facts_of_context(context, PACKAGE_VERSION);
    request::facts_from_core(&facts).map_err(|e| format!("the package's facts: {e:#}"))
}

/// What [`compile_project`] reports of each file: the editor's diagnostics,
/// and its IR. A file's IR is frozen with the whole set as context (so
/// `use` across files resolves) whether or not the package builds, so it
/// shows while another file has errors; generation and the description wait
/// for the package to build ([`build`]).
///
/// The package's envelope and handshake (its own, or core's defaults) are
/// frozen into every protocol that doesn't write one, as `comline build`
/// does, so the IR shows what the wire runs.
fn interpret_project(files: &[FileInput]) -> CompileProjectResult {
    let mut context =
        ProjectInterpreter::from_config_source(CONGREGATION).expect("static congregation parses");
    // Frozen as a build freezes it: its `id` is in the facts.
    context.config_frozen = Some(
        comline_core::package::config::ir::interpreter::interpret::interpret_context(
            &context, None,
        )
        .expect("static congregation interprets"),
    );
    struct Parsed {
        segments: Vec<String>,
        decls: Option<Vec<rust_sitter::Spanned<Declaration>>>,
    }

    // First pass: parse everything, register the good ones on the context so
    // later files' `use` statements can see them.
    let mut parsed: Vec<Parsed> = Vec::with_capacity(files.len());
    for f in files {
        let segments = namespace_segments(&f.path);
        let pr = parser::parse(&f.source).expect("parser never errors internally");
        let decls = pr.document.map(|d| d.0);

        if let Some(decls) = &decls {
            context
                .schema_contexts
                .push(Rc::new(RefCell::new(SchemaContext::with_declarations(
                    decls.clone(),
                    segments.clone(),
                    CodeMap::new(),
                ))));
        }
        parsed.push(Parsed { segments, decls });
    }

    // Second pass: interpret each file against the whole context.
    let frozen: Vec<Option<Vec<FrozenUnit>>> = parsed
        .iter()
        .map(|p| {
            let decls = p.decls.clone()?;
            let mut units = IncrementalInterpreter::from_declarations_with_context(
                decls,
                &p.segments,
                &context,
            );
            // Match `comline build`: a leading `Namespace` unit before validation.
            units.insert(0, FrozenUnit::Namespace(p.segments.join("::")));
            Some(units)
        })
        .collect();
    // The package's envelope and handshake, into every protocol that doesn't
    // write one: the handshake is one for the package, so all the files at
    // once.
    let mut frozen: Vec<(usize, Vec<FrozenUnit>)> = frozen
        .into_iter()
        .enumerate()
        .filter_map(|(i, units)| Some((i, units?)))
        .collect();
    {
        let config = context.config_frozen.as_deref().unwrap_or(&[]);
        let mut all: Vec<&mut [FrozenUnit]> =
            frozen.iter_mut().map(|(_, units)| units.as_mut_slice()).collect();
        apply_package_wire(&mut all, config);
    }
    let mut frozen = frozen.into_iter().peekable();

    // Third pass: report each file, with what the editor says of it.
    let mut diagnostics = editor_diagnostics(files).into_iter();
    let mut reports = Vec::with_capacity(files.len());
    for (i, (f, p)) in files.iter().zip(parsed).enumerate() {
        let namespace = p.segments.join("::");
        let diagnostics = diagnostics.next().unwrap_or_default();

        let units = match frozen.peek() {
            Some((at, _)) if *at == i => frozen.next().map(|(_, units)| units),
            _ => None,
        };
        let Some(units) = units else {
            reports.push(FileReport {
                path: f.path.clone(),
                namespace,
                ok: false,
                diagnostics,
                ir: None,
                units: 0,
            });
            continue;
        };

        // It would build when the editor has no error for it.
        let ok = !diagnostics
            .iter()
            .any(|d| d.severity == Some(DiagnosticSeverity::ERROR));

        reports.push(FileReport {
            path: f.path.clone(),
            namespace,
            ok,
            diagnostics,
            ir: Some(format!("{units:#?}")),
            units: units.len(),
        });
    }
    CompileProjectResult { files: reports }
}

/// `chat.ids` → `["chat"]`, `wire/frame.ids` → `["wire", "frame"]`. Falls back
/// to `["main"]` for an empty or extension-only name.
fn namespace_segments(path: &str) -> Vec<String> {
    let stem = path
        .strip_suffix(SCHEMA_EXTENSION)
        .and_then(|stem| stem.strip_suffix('.'))
        .unwrap_or(path);
    let segments: Vec<String> = stem
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if segments.is_empty() {
        vec!["main".to_string()]
    } else {
        segments
    }
}

fn plain_error(message: String) -> Diagnostic {
    Diagnostic {
        range: Range::default(),
        severity: Some(DiagnosticSeverity::ERROR),
        source: Some("comline".to_string()),
        message,
        ..Default::default()
    }
}

// ── protocol description (drives the simulation) ─────────────────────────

#[derive(Serialize)]
struct ProjectShape {
    schemas: Vec<SchemaShape>,
    /// The package's connection, when its protocols run on one.
    #[serde(skip_serializing_if = "Option::is_none")]
    connection: Option<ConnectionShape>,
}

/// `comline.handshake@2`'s parameters. A struct, not a map, so it crosses into JS as a
/// plain object.
#[derive(Serialize)]
struct Handshake2ParamsShape {
    scope: String,
    newer_consumer: String,
    same_version_differs: String,
    exchange: String,
}

/// The package's connection: what every protocol on it shares.
#[derive(Serialize)]
struct ConnectionShape {
    /// Canonical: `comline.call@3`, `comline.call@2`, ...
    envelope: String,
    /// Canonical: `comline.handshake@2`, `comline.handshake@1` or `none`.
    handshake: String,
    /// `comline.handshake@2`'s four parameters, each as written or its default.
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Handshake2ParamsShape>,
    /// Under `comline.handshake@2`: the `Hello` this package's ends send, hex, as the
    /// generators embed it. Built from the facts of a first version, so its
    /// numbers and lines are provisional, as a first build's are.
    #[serde(skip_serializing_if = "Option::is_none")]
    hello: Option<String>,
}

#[derive(Serialize)]
struct SchemaShape {
    /// `::`-joined, e.g. `chat` or `wire::frame`.
    namespace: String,
    /// `comline-core`'s `schema_ir_hash` as `0x`-prefixed 16 hex digits — the
    /// value the generators emit as `IR_HASH`, so a sim connection's handshake
    /// mirrors a real one.
    ir_hash: String,
    protocols: Vec<ProtocolShape>,
    errors: Vec<ErrorShape>,
    /// Every struct / enum in the schema, so the call form can render nested
    /// inputs.
    types: Vec<TypeDef>,
}

#[derive(Serialize)]
struct ProtocolShape {
    name: String,
    /// `"comline.call@1"` | `"comline.call@2"` | `"comline.call@3"` | `"jsonrpc@1"` —
    /// from the protocol's `@envelope`, else the package's (core's default,
    /// `comline.call@3`).
    envelope: String,
    /// The number its frames carry on the package connection: its wire
    /// number from the facts under an envelope that calls by number, else its
    /// position in the package.
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<u16>,
    functions: Vec<FnShape>,
}

#[derive(Serialize)]
struct FnShape {
    name: String,
    /// 0-based position in the protocol — the `Call` id `resolveKind` matches.
    index: u32,
    /// What its call carries on the wire: its wire number under an envelope
    /// that calls by number (`comline.call@3`), else its position.
    #[serde(skip_serializing_if = "Option::is_none")]
    call: Option<u16>,
    /// No `_return` at all — a fire-and-forget `notify`, not `Some(Unit)`.
    oneway: bool,
    args: Vec<ArgShape>,
    returns: Option<TypeRef>,
    throws: Vec<ThrowShape>,
}

#[derive(Serialize)]
struct ArgShape {
    name: String,
    ty: TypeRef,
}

#[derive(Serialize)]
struct ThrowShape {
    ordinal: u16,
    /// The error's name, or `"<unresolved>"` for a bare `throws` slot.
    name: String,
}

#[derive(Serialize)]
struct ErrorShape {
    ordinal: u16,
    name: String,
    message: String,
    fields: Vec<FieldShape>,
}

#[derive(Serialize)]
struct FieldShape {
    name: String,
    ty: TypeRef,
    optional: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum TypeDef {
    Struct {
        name: String,
        fields: Vec<FieldShape>,
    },
    Enum {
        name: String,
        variants: Vec<String>,
    },
    /// `type Name = target`: a name for another type, so a field of this
    /// type renders as, and encodes as, the target.
    Alias {
        name: String,
        of: TypeRef,
    },
}

/// A type reference in a signature: core's frozen `TypeRef`, with each named
/// type classified as declared in this project (`ref`) or not (`prim`).
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum TypeRef {
    Prim {
        name: String,
    },
    Ref {
        name: String,
    },
    /// `len` is a fixed array's length (`u8[4]`), `max` a bounded one's
    /// maximum (`u8[max 4]`); both absent for an unbounded `T[]`.
    Array {
        of: Box<TypeRef>,
        #[serde(skip_serializing_if = "Option::is_none")]
        len: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max: Option<u64>,
    },
    Unit,
    Union {
        of: Vec<TypeRef>,
    },
}

/// Parse and freeze every file, then describe each frozen schema's protocols,
/// errors and types. `files` is `[{ path, source }]`.
#[wasm_bindgen]
pub fn describe_project(files: JsValue) -> JsValue {
    let files: Vec<FileInput> = match serde_wasm_bindgen::from_value(files) {
        Ok(f) => f,
        Err(_) => {
            return to_js(&ProjectShape {
                schemas: vec![],
                connection: None,
            })
        }
    };
    // What `comline build` would freeze, and the request `comline
    // generation` would build from it, for the facts and the connection;
    // nothing while the package doesn't build.
    let Ok(context) = build(&files) else {
        return to_js(&ProjectShape {
            schemas: vec![],
            connection: None,
        });
    };
    let frozen = own_schemas(&context);
    let request = request_from(&context, "rust", "code").ok();

    // Struct / enum names across the whole project, so a cross-file type
    // reference still classifies as `ref` (not an opaque scalar).
    let known: HashSet<&str> = frozen
        .iter()
        .flat_map(|(_, units)| units.iter())
        .filter_map(|u| match u {
            FrozenUnit::Struct(unit_items::Struct { name, .. })
            | FrozenUnit::Enum(unit_items::Enum { name, .. })
            | FrozenUnit::TypeAlias(unit_items::TypeAlias { name, .. }) => Some(name.as_str()),
            _ => None,
        })
        .collect();

    let mut schemas: Vec<SchemaShape> = frozen
        .iter()
        .map(|(ns_path, units)| describe_schema(ns_path, units, &known))
        .collect();
    let connection = request
        .as_ref()
        .and_then(|req| describe_connection(req, &mut schemas));
    to_js(&ProjectShape {
        schemas,
        connection,
    })
}

/// The package's own schemas `context` compiled, without the std ones they
/// use.
fn own_schemas(context: &ProjectContext) -> Vec<(String, Vec<FrozenUnit>)> {
    let (schemas, provenance) = compiled(context);
    schemas
        .into_iter()
        .filter(|(namespace, _)| provenance.get(namespace) == Some(&Provenance::Own))
        .collect()
}

/// The package connection of `req`, and each protocol's and call's numbers
/// on it in `schemas`, as the generators address them.
fn describe_connection(
    req: &GenerateRequest,
    schemas: &mut [SchemaShape],
) -> Option<ConnectionShape> {
    use comline_codegen::connections;
    use comline_codegen::facts;

    for (ns_path, units) in &req.schemas {
        let namespace = ns_path.replace('/', "::");
        for unit in units {
            let FrozenUnit::Protocol(unit_items::Protocol {
                name,
                parameters,
                functions,
                ..
            }) = unit
            else {
                continue;
            };
            let Ok(addressing) = facts::addressing(
                req,
                ns_path,
                name,
                parameters,
                functions,
            ) else {
                continue;
            };
            let Some(shape) = schemas
                .iter_mut()
                .filter(|s| s.namespace == namespace)
                .flat_map(|s| s.protocols.iter_mut())
                .find(|p| &p.name == name)
            else {
                continue;
            };
            shape.number = Some(addressing.protocol);
            for (f, call) in shape.functions.iter_mut().zip(addressing.calls) {
                f.call = Some(call);
            }
        }
    }

    let connection = connections::package_connection(&req.schemas).ok()??;
    let handshake2 = connection.handshake == "comline.handshake@2";
    let params = handshake2.then(|| {
        let p = facts::Handshake2Params::of(&connection.handshake_value);
        Handshake2ParamsShape {
            scope: p.scope,
            newer_consumer: p.newer_consumer,
            same_version_differs: p.same_version_differs,
            exchange: p.exchange,
        }
    });
    let hello = handshake2
        .then(|| facts::hello(req, &connection).ok())
        .flatten()
        .map(|(bytes, _)| bytes.iter().map(|b| format!("{b:02x}")).collect());
    Some(ConnectionShape {
        envelope: connection.envelope,
        handshake: connection.handshake,
        params,
        hello,
    })
}

fn describe_schema(ns_path: &str, units: &[FrozenUnit], known: &HashSet<&str>) -> SchemaShape {
    let errors: Vec<ErrorShape> = units
        .iter()
        .filter_map(|u| match u {
            FrozenUnit::Error(unit_items::Error {
                ordinal,
                name,
                message,
                fields,
                ..
            }) => Some(ErrorShape {
                ordinal: *ordinal,
                name: name.clone(),
                message: message.clone(),
                fields: fields
                    .iter()
                    .filter_map(|f| field_shape(f, known))
                    .collect(),
            }),
            _ => None,
        })
        .collect();

    let types = units
        .iter()
        .filter_map(|u| match u {
            FrozenUnit::Struct(unit_items::Struct { name, fields, .. }) => Some(TypeDef::Struct {
                name: name.clone(),
                fields: fields
                    .iter()
                    .filter_map(|f| field_shape(f, known))
                    .collect(),
            }),
            FrozenUnit::Enum(unit_items::Enum { name, variants, .. }) => Some(TypeDef::Enum {
                name: name.clone(),
                variants: variants.iter().filter_map(enum_variant_name).collect(),
            }),
            FrozenUnit::TypeAlias(unit_items::TypeAlias { name, target, .. }) => Some(TypeDef::Alias {
                name: name.clone(),
                of: type_ref(target, known),
            }),
            _ => None,
        })
        .collect();

    let protocols = units
        .iter()
        .filter_map(|u| match u {
            FrozenUnit::Protocol(unit_items::Protocol {
                name,
                parameters,
                functions,
                ..
            }) => Some(ProtocolShape {
                name: name.clone(),
                envelope: envelope_of(parameters),
                number: None,
                functions: functions
                    .iter()
                    .enumerate()
                    .filter_map(|(i, fu)| fn_shape(i as u32, fu, &errors, known))
                    .collect(),
            }),
            _ => None,
        })
        .collect();

    SchemaShape {
        namespace: ns_path.replace('/', "::"),
        ir_hash: format!("{:#018x}", schema_ir_hash(units)),
        protocols,
        errors,
        types,
    }
}

/// The envelope a protocol is generated with, by name.
///
/// The accepted spellings come from core rather than a copy kept here.
/// A copy had drifted: it was missing `json-rpc`, so a protocol both real
/// generators emit as JSON-RPC was rendered as comline.call in the
/// playground - the one place a reader would compare them side by side.
///
/// Read through core's `EnvelopeValue`, so `"jsonrpc@1"` and
/// `{ name = "jsonrpc@1", ... }` are the same envelope here as everywhere.
///
/// The package's envelope, or core's default (`comline.call@3`), is frozen
/// into every protocol that names none ([`build`]); an absent
/// one is what it has always meant, `comline.call@2` (`IMPLICIT_ENVELOPE`).
fn envelope_of(params: &[FrozenUnit]) -> String {
    EnvelopeValue::of_protocol(params)
        .map_or(IMPLICIT_ENVELOPE, |f| f.name)
        .to_string()
}

fn field_shape(u: &FrozenUnit, known: &HashSet<&str>) -> Option<FieldShape> {
    match u {
        FrozenUnit::Field(unit_items::Field {
            name, ty, optional, ..
        }) => Some(FieldShape {
            name: name.clone(),
            ty: type_ref(ty, known),
            optional: *optional,
        }),
        _ => None,
    }
}

fn enum_variant_name(u: &FrozenUnit) -> Option<String> {
    match u {
        FrozenUnit::EnumVariant(name, _) => Some(name.clone()),
        _ => None,
    }
}

fn fn_shape(
    index: u32,
    u: &FrozenUnit,
    errors: &[ErrorShape],
    known: &HashSet<&str>,
) -> Option<FnShape> {
    match u {
        FrozenUnit::Function(unit_items::Function {
            name,
            arguments,
            _return,
            throws,
            ..
        }) => Some(FnShape {
            name: name.clone(),
            index,
            call: None,
            oneway: _return.is_none(),
            args: arguments
                .iter()
                .map(|a| ArgShape {
                    name: a.name.clone(),
                    ty: type_ref(&a.ty, known),
                })
                .collect(),
            returns: _return.as_ref().map(|k| type_ref(k, known)),
            throws: throws
                .iter()
                .map(|ord| ThrowShape {
                    ordinal: *ord,
                    name: errors
                        .iter()
                        .find(|e| e.ordinal == *ord)
                        .map(|e| e.name.clone())
                        .unwrap_or_else(|| "<unresolved>".to_string()),
                })
                .collect(),
        }),
        _ => None,
    }
}

/// The only distinction the UI needs beyond core's own shape is "a type
/// declared in this project" (render its fields) vs. "anything else" (one
/// scalar input). The grammar reserves the primitive keywords, so a declared
/// name never collides with `u64` / `string` / …, and `known` (built from the
/// IR) decides.
fn type_ref(ty: &FrozenType, known: &HashSet<&str>) -> TypeRef {
    match ty {
        FrozenType::Unit => TypeRef::Unit,
        FrozenType::Union(members) => TypeRef::Union {
            of: members.iter().map(|m| type_ref(m, known)).collect(),
        },
        FrozenType::Primitive(p) => TypeRef::Prim {
            name: p.name().to_string(),
        },
        // Text is an array of `char` (`char[max 64]`): one string input.
        FrozenType::Array { element, .. }
            if matches!(**element, FrozenType::Primitive(PrimitiveType::Char)) =>
        {
            TypeRef::Prim {
                name: "string".to_string(),
            }
        }
        FrozenType::Array {
            element,
            length,
            max,
        } => TypeRef::Array {
            of: Box::new(type_ref(element, known)),
            len: *length,
            max: *max,
        },
        FrozenType::Named(n) if known.contains(n.as_str()) => TypeRef::Ref { name: n.clone() },
        FrozenType::Named(n) => TypeRef::Prim { name: n.clone() },
    }
}

// ── per-file editor services (LSP handlers) ──────────────────────────────

#[wasm_bindgen]
pub fn semantic_tokens(source: &str) -> JsValue {
    to_js(&semantic_tokens::get_semantic_tokens(source, &uri()))
}

/// Hover for the active file, in the whole package: a name `use`d from one
/// of the other files, or from std, resolves to its declaration there.
#[wasm_bindgen]
pub fn hover(files: JsValue, active_path: &str, line: u32, character: u32) -> JsValue {
    let files: Vec<FileInput> = serde_wasm_bindgen::from_value(files).unwrap_or_default();
    to_js(&hover_in(&files, active_path, Position { line, character }))
}

fn hover_in(
    files: &[FileInput],
    active_path: &str,
    position: Position,
) -> Option<lsp_types::Hover> {
    let (active, others) = active_in_package(files, active_path)?;
    hover_h::get_hover_info_with_project(&active.text, &active.uri, position, &others)
}

/// Completions for the active file, in the whole package: a type another
/// file or std declares is offered too, with the `use` it needs.
#[wasm_bindgen]
pub fn completions(files: JsValue, active_path: &str, line: u32, character: u32) -> JsValue {
    let files: Vec<FileInput> = serde_wasm_bindgen::from_value(files).unwrap_or_default();
    to_js(&completions_in(
        &files,
        active_path,
        Position { line, character },
    ))
}

fn completions_in(
    files: &[FileInput],
    active_path: &str,
    position: Position,
) -> Vec<lsp_types::CompletionItem> {
    let Some((active, others)) = active_in_package(files, active_path) else {
        return vec![];
    };
    completion::get_completions_with_project(&active.text, &active.uri, position, &others)
}

fn to_js<T: Serialize>(value: &T) -> JsValue {
    serde_wasm_bindgen::to_value(value).unwrap_or(JsValue::NULL)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(files: Vec<FileOut>) -> Vec<u8> {
        protocol::encode(&Response::Generate(protocol::Generated {
            files,
            diagnostics: vec![],
            fingerprint: None,
        }))
        .unwrap()
    }

    #[test]
    fn a_bad_path_refuses_the_whole_response() {
        let files = vec![
            FileOut {
                path: "ok.rs".into(),
                contents: b"fine".to_vec(),
            },
            FileOut {
                path: "../escape.rs".into(),
                contents: vec![],
            },
        ];
        let error = checked_files(&response(files)).unwrap_err();
        assert!(
            error.contains("`../escape.rs`") && error.contains("nothing was written"),
            "{error}"
        );
    }

    #[test]
    fn an_error_response_or_garbage_is_refused() {
        let error = protocol::encode(&Response::Error {
            message: "no".into(),
        })
        .unwrap();
        assert_eq!(checked_files(&error).unwrap_err(), "the generator: no");
        assert!(checked_files(b"not cbor")
            .unwrap_err()
            .contains("doesn't decode"));
    }

    fn description(
        protocols: (u32, u32),
        ir_formats: Vec<u32>,
        languages: &[(&str, &str)],
    ) -> Vec<u8> {
        let languages = languages
            .iter()
            .map(|(id, floor)| LanguageInfo {
                id: id.to_string(),
                ext: "x".into(),
                versions: protocol::VersionsInfo {
                    floor: floor.to_string(),
                    changes: vec![],
                    verified_up_to: floor.to_string(),
                    forward_compatible: true,
                },
                support: vec![],
                docs: Default::default(),
            })
            .collect();
        protocol::encode(&Response::Describe(Description {
            languages,
            protocols,
            ir_formats,
            renderers: vec![],
        }))
        .unwrap()
    }

    const NAME: &str = "g.wasm";

    #[test]
    fn a_description_is_checked_as_the_cli_checks_it() {
        let (p, ir) = (protocol::PROTOCOL_VERSION, protocol::IR_FORMAT);
        let good = description(
            (p, p),
            vec![ir],
            &[("rust", "1.0.0"), ("rust", "1.80.0"), ("rust", "9.0.0")],
        );
        let picked = checked_description(&good, NAME, "rust").unwrap();
        assert_eq!(picked.versions.floor, "1.80.0");

        let error = checked_description(
            &description((7, 7), vec![ir], &[("rust", "1.0.0")]),
            NAME,
            "rust",
        )
        .unwrap_err();
        assert_eq!(
            error,
            format!("generator `{NAME}` speaks generator protocol 7, and this comline speaks protocol {p}")
        );
        let error = checked_description(&description((p + 1, p + 3), vec![ir], &[]), NAME, "rust")
            .unwrap_err();
        assert!(
            error.contains(&format!("protocol {} to {}", p + 1, p + 3)),
            "{error}"
        );

        let error = checked_description(
            &description((p, p), vec![ir + 1], &[("rust", "1.0.0")]),
            NAME,
            "rust",
        )
        .unwrap_err();
        assert_eq!(
            error,
            format!(
                "generator `{NAME}` reads IR format {}, and this comline writes IR format {ir}",
                ir + 1
            )
        );

        let error = checked_description(
            &description((p, p), vec![ir], &[("go", "1.0")]),
            NAME,
            "rust",
        )
        .unwrap_err();
        assert_eq!(
            error,
            format!("generator `{NAME}` doesn't generate `rust`; it offers `go`")
        );

        let error = checked_description(
            &description((p, p), vec![ir], &[("rust", "9.0.0")]),
            NAME,
            "rust",
        )
        .unwrap_err();
        assert_eq!(
            error,
            format!(
                "generator `{NAME}` handles `rust` from `9.0.0` on, not `{}`",
                comline_codegen_rust::LANG_VERSION
            )
        );
    }

    #[test]
    fn a_description_that_isnt_one_is_refused() {
        let error = protocol::encode(&Response::Error {
            message: "no".into(),
        })
        .unwrap();
        assert_eq!(
            checked_description(&error, NAME, "rust").unwrap_err(),
            format!("generator `{NAME}` refused to describe itself: no")
        );
        assert!(checked_description(&response(vec![]), NAME, "rust")
            .unwrap_err()
            .contains("with generated files"));
        assert!(checked_description(b"junk", NAME, "rust")
            .unwrap_err()
            .contains("isn't a protocol response"));
    }

    #[test]
    fn a_file_name_minus_its_schema_extension_is_its_namespace() {
        assert_eq!(namespace_segments("chat.ids"), ["chat"]);
        assert_eq!(namespace_segments("wire/frame.ids"), ["wire", "frame"]);
        assert_eq!(namespace_segments("aids"), ["aids"]);
        assert_eq!(namespace_segments(".ids"), ["main"]);
    }

    #[test]
    fn the_describe_request_decodes_as_one() {
        let request: Request = protocol::decode(&encode_describe().unwrap()).unwrap();
        assert_eq!(request, Request::describe());
    }

    use comline_core::schema::ir::frozen::unit::ConfigValue;

    fn envelope_param(written: &str) -> Vec<FrozenUnit> {
        vec![FrozenUnit::Property {
            name: "envelope".to_string(),
            value: ConfigValue::Str(written.to_string()),
        }]
    }

    #[test]
    fn every_envelope_spelling_core_accepts_resolves_here_too() {
        // The bug this replaced: `json-rpc` was missing from the local
        // table, so a protocol the real generators emit as JSON-RPC
        // rendered as comline.call in the playground - the one place the
        // two are compared side by side.
        for spelling in ["jsonrpc@1", "jsonrpc", "json-rpc", "jsonrpc-2.0"] {
            assert_eq!(
                envelope_of(&envelope_param(spelling)),
                "jsonrpc@1",
                "{spelling}"
            );
        }
        assert_eq!(
            envelope_of(&envelope_param("comline.call@1")),
            "comline.call@1"
        );
    }

    #[test]
    fn an_envelope_dictionary_names_its_envelope() {
        let dict = vec![FrozenUnit::Property {
            name: "envelope".to_string(),
            value: ConfigValue::Dict(vec![
                ("name".to_string(), ConfigValue::Str("json-rpc".to_string())),
                (
                    "method_names".to_string(),
                    ConfigValue::Name("qualified".to_string()),
                ),
            ]),
        }];
        assert_eq!(envelope_of(&dict), "jsonrpc@1");
    }

    #[test]
    fn a_type_alias_is_described_and_references_to_it_are_refs() {
        let files = vec![FileInput {
            path: "alias.ids".to_string(),
            source: "type Handle = char[max 32]\n\nstruct Account {\n    owner: Handle\n}\n"
                .to_string(),
        }];
        let frozen = own_schemas(&build(&files).unwrap());
        let known: HashSet<&str> = frozen
            .iter()
            .flat_map(|(_, units)| units.iter())
            .filter_map(|u| match u {
                FrozenUnit::Struct(unit_items::Struct { name, .. })
                | FrozenUnit::Enum(unit_items::Enum { name, .. })
                | FrozenUnit::TypeAlias(unit_items::TypeAlias { name, .. }) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        let (ns, units) = &frozen[0];
        let schema = serde_json::to_value(describe_schema(ns, units, &known)).unwrap();
        let types = schema["types"].as_array().unwrap();

        let alias = types
            .iter()
            .find(|t| t["name"] == "Handle")
            .expect("alias described");
        assert_eq!(
            *alias,
            serde_json::json!({"kind":"alias","name":"Handle","of":{"kind":"prim","name":"string"}})
        );
        let account = types
            .iter()
            .find(|t| t["name"] == "Account")
            .expect("struct described");
        assert_eq!(
            account["fields"][0]["ty"],
            serde_json::json!({"kind":"ref","name":"Handle"})
        );
    }

    #[test]
    fn no_envelope_reads_as_the_implicit_call2() {
        assert_eq!(envelope_of(&[]), "comline.call@2");
        assert_eq!(
            envelope_of(&envelope_param("comline.call@2")),
            "comline.call@2"
        );
    }

    fn chat() -> Vec<FileInput> {
        vec![FileInput {
            path: "chat.ids".to_string(),
            source: "protocol Chat {\n    function send(text: char[max 64]) -> bool;\n    function leave();\n}\n\n\
                     protocol Presence {\n    function ping();\n}\n"
                .to_string(),
        }]
    }

    #[test]
    fn a_package_taking_the_defaults_runs_call3_and_handshake2() {
        let report = interpret_project(&chat());
        assert!(report.files[0].ok, "{:?}", report.files[0].diagnostics);
        let schemas = own_schemas(&build(&chat()).unwrap());
        let (_, units) = &schemas[0];
        for unit in units {
            if let FrozenUnit::Protocol(unit_items::Protocol {
                name, parameters, ..
            }) = unit
            {
                assert_eq!(envelope_of(parameters), "comline.call@3", "{name}");
                assert_eq!(
                    comline_codegen::connections::handshake_name(parameters),
                    "comline.handshake@2",
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn generating_a_default_package_carries_first_version_facts() {
        for target in ["rust", "typescript"] {
            let req = request_for(&chat(), target, "code").unwrap();
            let facts = req.facts.as_ref().expect("the default package needs facts");
            assert_eq!(facts.id.as_deref(), Some(PACKAGE_ID));
            assert_eq!(facts.version, PACKAGE_VERSION);
            let numbers: Vec<(String, u16, Vec<u16>)> = facts
                .protocols
                .iter()
                .map(|p| {
                    (
                        p.name.clone(),
                        p.number,
                        p.functions.iter().map(|f| f.number).collect(),
                    )
                })
                .collect();
            assert_eq!(
                numbers,
                vec![
                    ("Chat".to_string(), 0, vec![0, 1]),
                    ("Presence".to_string(), 1, vec![0])
                ],
                "{facts:?}"
            );
            let files = generate(&req).unwrap_or_else(|e| panic!("{target}: {e}"));
            assert!(!files.is_empty(), "{target}");
        }
    }

    #[test]
    fn a_package_off_the_defaults_needs_no_facts() {
        let files = vec![FileInput {
            path: "rpc.ids".to_string(),
            source: "@envelope = \"jsonrpc@1\"\nprotocol Rpc {\n    function ping();\n}\n\n\
                     settings {\n    annotations.envelope.allowed = true\n}\n"
                .to_string(),
        }];
        let req = request_for(&files, "rust", "code").unwrap();
        assert!(req.facts.is_none());
        generate(&req).unwrap();
    }

    #[test]
    fn the_description_carries_wire_numbers_and_the_handshake2_hello() {
        let req = request_for(&chat(), "rust", "code").unwrap();
        let frozen = own_schemas(&build(&chat()).unwrap());
        let known = HashSet::new();
        let mut schemas: Vec<SchemaShape> = frozen
            .iter()
            .map(|(ns, units)| describe_schema(ns, units, &known))
            .collect();
        let connection = describe_connection(&req, &mut schemas).expect("a package connection");
        assert_eq!(
            (connection.envelope.as_str(), connection.handshake.as_str()),
            ("comline.call@3", "comline.handshake@2")
        );
        assert_eq!(connection.params.as_ref().unwrap().exchange, "offer");
        let hello = connection.hello.expect("a comline.handshake@2 hello");
        assert!(
            hello.starts_with("434f0201"),
            "the Hello message's magic, version and type: {hello}"
        );
        assert!(hello.contains(PACKAGE_ID), "{hello}");

        let shape = serde_json::to_value(&schemas[0]).unwrap();
        assert_eq!(shape["protocols"][0]["envelope"], "comline.call@3");
        assert_eq!(shape["protocols"][0]["number"], 0);
        assert_eq!(shape["protocols"][1]["number"], 1);
        let calls: Vec<_> = shape["protocols"][0]["functions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["call"].clone())
            .collect();
        assert_eq!(calls, vec![serde_json::json!(0), serde_json::json!(1)]);
    }

    fn file(path: &str, source: &str) -> FileInput {
        FileInput {
            path: path.to_string(),
            source: source.to_string(),
        }
    }

    #[test]
    fn a_file_has_the_editors_diagnostics() {
        // `comline build` refuses a `string` with no maximum; core's
        // validation alone, which the playground ran, didn't.
        let report =
            interpret_project(&[file("chat.ids", "struct Message {\n    body: string\n}\n")]);
        let chat = &report.files[0];
        assert!(!chat.ok);
        assert!(
            chat.diagnostics.iter().any(|d| {
                d.code
                    == Some(lsp_types::NumberOrString::String(
                        "bounds::unbounded".into(),
                    ))
            }),
            "{:?}",
            chat.diagnostics
        );
        assert!(chat.ir.is_some(), "its IR shows all the same");
    }

    #[test]
    fn a_package_that_doesnt_build_generates_nothing() {
        let files = [file(
            "chat.ids",
            "protocol Chat {\n    function send(text: string);\n}\n",
        )];
        let error = request_for(&files, "rust", "code").unwrap_err();
        assert!(error.starts_with("the package doesn't build"), "{error}");
        assert!(own_schemas_or_none(&files).is_none());
    }

    fn own_schemas_or_none(files: &[FileInput]) -> Option<Vec<(String, Vec<FrozenUnit>)>> {
        build(files).ok().map(|context| own_schemas(&context))
    }

    #[test]
    fn a_package_using_std_builds_and_generates_without_describing_std() {
        let files = [file(
            "exchange.ids",
            "use std::http::{Request, Response}\n\n\
             protocol Proxy {\n    function forward(request: Request) -> Response;\n}\n",
        )];
        let report = interpret_project(&files);
        assert!(report.files[0].ok, "{:?}", report.files[0].diagnostics);
        for target in ["rust", "typescript"] {
            let req = request_for(&files, target, "code").unwrap();
            generate(&req).unwrap_or_else(|e| panic!("{target}: {e}"));
        }
        let schemas = own_schemas_or_none(&files).unwrap();
        let namespaces: Vec<&str> = schemas.iter().map(|(ns, _)| ns.as_str()).collect();
        assert_eq!(namespaces, ["exchange"]);
    }

    #[test]
    fn completion_offers_another_files_type_with_its_use() {
        let files = [
            file("types.ids", "struct Message {\n    body: char[max 64]\n}\n"),
            file(
                "chat.ids",
                "protocol Chat {\n    function send(m: Mes);\n}\n",
            ),
        ];
        let items = completions_in(&files, "chat.ids", Position::new(1, 23));
        let message = items
            .iter()
            .find(|i| i.label == "Message")
            .unwrap_or_else(|| panic!("{:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>()));
        let edits = message.additional_text_edits.as_deref().unwrap_or_default();
        assert!(
            edits
                .iter()
                .any(|e| e.new_text.contains("use package::types")),
            "{edits:?}"
        );
    }

    #[test]
    fn hover_resolves_a_type_another_file_declares() {
        let files = [
            file("types.ids", "/// A chat line.\nstruct Message {\n    body: char[max 64]\n}\n"),
            file(
                "chat.ids",
                "use package::types::Message\n\nprotocol Chat {\n    function send(m: Message);\n}\n",
            ),
        ];
        let hover = hover_in(&files, "chat.ids", Position::new(3, 22)).expect("a hover");
        let text = serde_json::to_string(&hover.contents).unwrap();
        assert!(text.contains("A chat line."), "{text}");
    }
}
