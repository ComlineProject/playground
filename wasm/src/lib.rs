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
//!   resolution, then per-file diagnostics (parse errors + `comline-core`
//!   validation) and per-file IR.
//! - [`generate_project`] — the whole set's frozen IR → generated files.
//! - [`describe_project`] — the frozen IR as a machine-readable protocol
//!   description (namespace, `ir_hash`, functions, errors, types) for the
//!   simulation to drive.
//! - [`semantic_tokens`] / [`hover`] / [`completions`] — the LSP handlers, run
//!   against the active file, so highlighting / hover / autocomplete match
//!   `comline-lsp`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

use comline_core::package::config::ir::context::ProjectContext;
use comline_core::package::config::ir::frozen::FrozenUnit as ConfigUnit;
use comline_core::package::config::ir::interpreter::ProjectInterpreter;
use comline_core::schema::idl::annotations::{EnvelopeValue, DEFAULT_FORMAT, IMPLICIT_ENVELOPE};
use comline_core::schema::idl::grammar::Declaration;
use comline_core::schema::ir::compiler::interpreter::incremental::IncrementalInterpreter;
use comline_core::schema::ir::compiler::import_resolver::ProjectImports;
use comline_core::schema::ir::context::SchemaContext;
use comline_core::schema::ir::frozen::schema_ir_hash;
use comline_core::schema::ir::frozen::types::{PrimitiveType, TypeRef as FrozenType};
use comline_core::schema::ir::frozen::unit::FrozenUnit;
use comline_core::schema::ir::frozen::unit_items;
use comline_core::schema::ir::validation;
use comline_core::utils::codemap::CodeMap;

use comline_codegen::protocol::{
    self, Description, FileOut, LanguageInfo, Request, Response, TargetLanguage,
};
use comline_codegen::versions::LangVersion;
use comline_codegen::{GenerateRequest, Mode, PackageMeta};

use comline_language_server::analysis::diagnostics::generate_diagnostics;
use comline_core::schema::ir::package_wire::apply_package_wire;
use comline_language_server::handlers::{completion, hovers::ids as hover_h, semantic_tokens};
use comline_language_server::parser;
use comline_language_server::util::byte_range_to_lsp_range;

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

/// Schema file extension (`comline-core`'s `SCHEMA_EXTENSION`), stripped when
/// turning a virtual file name into a namespace.
const SCHEMA_EXT: &str = ".ids";

fn uri() -> Url {
    Url::parse("file:///playground.ids").expect("static uri")
}

/// A virtual file's own URI, for multi-file hover — the exact form doesn't
/// matter (hover never surfaces it back to the caller), it only needs to be
/// distinct per file.
fn file_uri(path: &str) -> Url {
    Url::parse(&format!("file:///{path}")).unwrap_or_else(|_| uri())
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
    to_js(&interpret_project(&files).report)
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

    let generated = match req.target.language.as_str() {
        "rust" => comline_codegen_rust::generate_rust(&req),
        _ => comline_codegen_typescript::generate_typescript(&req),
    };

    to_js(&match generated {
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
        Err(e) => GenerateResult {
            files: vec![],
            error: Some(e.to_string()),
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

/// The most generated file contents one response may carry, all files
/// together: the CLI's limit (`external::GENERATED_CAP`).
pub const GENERATED_CAP: usize = 256 * 1024 * 1024;

/// An external generator's stdout, decoded into what [`generate_project`]
/// returns: `{ files, error }`. Checked as the CLI checks it: an error
/// response, a description, a bad path or too much output is refused
/// whole, with nothing in `files`.
#[wasm_bindgen]
pub fn decode_response(bytes: &[u8]) -> JsValue {
    let result = match checked_files(bytes, GENERATED_CAP) {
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
/// it (`External::describe`, then `external::select`) against what this
/// playground would ask for `target`: the protocol version, the IR format,
/// and the target's language and version. `who` names the generator in
/// messages (`` generator `x.wasm` ``). `{ language, floor, error: null }`,
/// or `{ language: null, floor: null, error }`.
#[wasm_bindgen]
pub fn check_description(bytes: &[u8], who: &str, target: &str) -> JsValue {
    to_js(&match checked_description(bytes, who, target) {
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

fn checked_description(bytes: &[u8], who: &str, target: &str) -> Result<LanguageInfo, String> {
    let description = match protocol::decode::<Response>(bytes) {
        Ok(Response::Describe(d)) => d,
        Ok(Response::Error { message }) => {
            return Err(format!("{who} refused to describe itself: {message}"))
        }
        Ok(Response::Generate(_) | Response::Render(_)) => {
            return Err(format!("{who} answered `Describe` with generated files"))
        }
        Err(e) => {
            return Err(format!(
                "{who} answered with something that isn't a protocol response: {e}"
            ))
        }
    };
    check_versions(&description, who)?;
    let (language, version) = target_language(target)?;
    select(who, &description, language, version).cloned()
}

/// The CLI's protocol and IR checks (`External::describe`).
fn check_versions(description: &Description, who: &str) -> Result<(), String> {
    let (min, max) = description.protocols;
    let ours = protocol::PROTOCOL_VERSION;
    if !(min..=max).contains(&ours) {
        let theirs = if min == max {
            min.to_string()
        } else {
            format!("{min} to {max}")
        };
        return Err(format!(
            "{who} speaks generator protocol {theirs}, and this playground speaks protocol {ours}"
        ));
    }
    let ir = protocol::IR_FORMAT;
    if !description.ir_formats.contains(&ir) {
        return Err(format!(
            "{who} reads IR format {}, and this playground writes IR format {ir}",
            list(description.ir_formats.iter())
        ));
    }
    Ok(())
}

/// `items` as `a, b, c`, or `none`.
fn list<T: std::fmt::Display>(items: impl Iterator<Item = T>) -> String {
    let all: Vec<String> = items.map(|i| i.to_string()).collect();
    if all.is_empty() {
        "none".to_string()
    } else {
        all.join(", ")
    }
}

/// The entry of `description` for `language#version`: the newest floor at
/// or below the version. The CLI's `external::select`.
fn select<'d>(
    who: &str,
    description: &'d Description,
    language: &str,
    version: &str,
) -> Result<&'d LanguageInfo, String> {
    let offered: Vec<&LanguageInfo> = description
        .languages
        .iter()
        .filter(|l| l.id.eq_ignore_ascii_case(language))
        .collect();
    if offered.is_empty() {
        return Err(format!(
            "{who} doesn't generate `{language}`; it offers {}",
            list(description.languages.iter().map(|l| format!("`{}`", l.id)))
        ));
    }
    let declared = LangVersion::parse(version).ok_or_else(|| {
        format!("`{language}#{version}`: `{version}` isn't a version - expected dotted numbers, like `1.70.0`")
    })?;
    offered
        .iter()
        .filter_map(|l| LangVersion::parse(&l.versions.floor).map(|floor| (floor, *l)))
        .filter(|(floor, _)| *floor <= declared)
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, l)| l)
        .ok_or_else(|| {
            format!(
                "{who} handles `{language}` from {} on, not `{version}`",
                list(offered.iter().map(|l| format!("`{}`", l.versions.floor)))
            )
        })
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

/// The files in an encoded response, after the CLI's checks
/// (`external::files`), with at most `cap` bytes of contents in all.
fn checked_files(bytes: &[u8], cap: usize) -> Result<Vec<FileOut>, String> {
    let who = "the generator";
    let generated = match protocol::decode::<Response>(bytes) {
        Ok(Response::Generate(generated)) => generated,
        Ok(Response::Error { message }) => return Err(format!("{who}: {message}")),
        Ok(Response::Describe(_)) => {
            return Err(format!("{who} answered `Generate` with a description"))
        }
        Ok(Response::Render(_)) => {
            return Err(format!(
                "{who} answered `Generate` with rendered documentation"
            ))
        }
        Err(e) => return Err(format!("{who}'s response doesn't decode: {e}")),
    };
    let mut total = 0usize;
    for file in &generated.files {
        check_path(&file.path).map_err(|why| {
            format!(
                "{who} returned the path `{}`, which {why}; nothing was written",
                file.path.escape_debug()
            )
        })?;
        total = total.saturating_add(file.contents.len());
    }
    if total > cap {
        return Err(format!(
            "{who} generated {total} bytes, over the {cap}-byte limit; nothing was written"
        ));
    }
    Ok(generated.files)
}

/// Why `path` can't be a generated file's path, if it can't: the CLI's rule
/// (`external::check_path`). It must be relative, `/`-separated and
/// normalized.
fn check_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("is empty");
    }
    if path.contains('\0') {
        return Err("contains a NUL");
    }
    if path.contains('\\') {
        return Err("contains a `\\` (a generated path is `/`-separated)");
    }
    if path.starts_with('/') {
        return Err("is absolute");
    }
    for component in path.split('/') {
        match component {
            "" => return Err("has an empty component"),
            "." | ".." => return Err("isn't normalized (it has a `.` or `..` component)"),
            c if c.contains(':') => return Err("has a `:` (a drive or stream prefix on Windows)"),
            _ => {}
        }
    }
    Ok(())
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
    let Interpreted {
        schemas,
        declared,
        context,
        ..
    } = interpret_project(files);
    if schemas.is_empty() {
        return Err("no schema parses".to_string());
    }

    let (language, version) = target_language(target)?;
    let mode = match mode {
        "lib" => Mode::Lib,
        _ => Mode::Code,
    };
    let mut req = GenerateRequest {
        mode,
        schemas,
        package: PackageMeta {
            name: "playground".to_string(),
            version: PACKAGE_VERSION.to_string(),
        },
        // The generator's own version, named by the generator rather than
        // restated here.
        target: TargetLanguage {
            language: language.to_string(),
            version: version.to_string(),
        },
        // The playground's congregation declares no `wire`: the default.
        wire_format: DEFAULT_FORMAT.to_string(),
        // No dependency bindings to reference in the browser - std is
        // generated inline, as it was before the flag existed.
        external_std: false,
        // The preview shows the checks; whether decoding runs them is a
        // consumer's `comline.toml` choice the playground has no file for.
        validate_on_decode: Default::default(),
        // `async` is a consumer's `comline.toml` choice too: the preview
        // shows the blocking form.
        async_api: false,
        // Filled just below.
        wire: Default::default(),
        facts: None,
        // The playground's package has no dependencies; `std` is left out
        // of both, as a sender predating them leaves it.
        dependencies: Vec::new(),
        provenance: Default::default(),
    };
    comline_codegen::wire::fill(
        &mut req,
        comline_core::wire::official::units(),
        &declared,
        &Default::default(),
    )
    .map_err(|e| format!("{e:#}"))?;
    // Wire numbers and the rest of `comline.handshake@2`'s facts, for a package that
    // needs them (the default one does). `comline generation` reads them from
    // the package's history; a playground package has none, so they're a
    // first version's.
    if comline_codegen::facts::needed(&req.schemas, &req.wire) {
        req.facts = Some(first_facts(&context)?);
    }
    Ok(req)
}

/// The facts of the playground's package as its first build would record
/// them: every line and "since" at [`PACKAGE_VERSION`], numbers in
/// declaration order. `context` is the one [`interpret_project`] froze.
fn first_facts(context: &ProjectContext) -> Result<comline_codegen::facts::PackageFacts, String> {
    let facts = comline_core::compat::facts_of_context(context, PACKAGE_VERSION);
    // The same fields under the same names: the generator protocol's mirror,
    // as the CLI converts it.
    serde_json::to_value(&facts)
        .and_then(serde_json::from_value)
        .map_err(|e| format!("the package's facts: {e}"))
}

/// The shared pipeline behind [`compile_project`] and [`generate_project`]:
/// build a `ProjectContext` from the cleanly-parsing files, then interpret each
/// one with full project context (so `use` across files resolves) and validate
/// it.
///
/// The package's envelope and handshake (its own, or core's defaults) are
/// frozen into every protocol that doesn't write one, as `comline build`
/// does, so the IR, the description and the generated code all show what
/// the wire runs.
fn interpret_project(files: &[FileInput]) -> Interpreted {
    let mut context =
        ProjectInterpreter::from_config_source(CONGREGATION).expect("static congregation parses");
    // Frozen as a build freezes it: its `id` is in the facts.
    context.config_frozen = Some(
        comline_core::package::config::ir::interpreter::interpret::interpret_context(
            &context, None,
        )
        .expect("static congregation interprets"),
    );
    // The wire entries the package declares, for `wire::fill`. The
    // congregation is in memory, so it declares none: core reads a wire
    // entry's profile from the package directory.
    let declared: Vec<ConfigUnit> = context
        .config_frozen
        .iter()
        .flatten()
        .filter(|u| matches!(u, ConfigUnit::WireDeclaration { .. }))
        .cloned()
        .collect();

    struct Parsed {
        segments: Vec<String>,
        decls: Option<Vec<rust_sitter::Spanned<Declaration>>>,
        parse_diags: Vec<Diagnostic>,
    }

    // First pass: parse everything, register the good ones on the context so
    // later files' `use` statements can see them.
    let mut parsed: Vec<Parsed> = Vec::with_capacity(files.len());
    // Where this package's own schema contexts start.
    let own_contexts = context.schema_contexts.len();
    for f in files {
        let segments = namespace_segments(&f.path);
        let pr = parser::parse(&f.source).expect("parser never errors internally");
        let parse_diags = generate_diagnostics(&f.source, &pr.errors);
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
        parsed.push(Parsed {
            segments,
            decls,
            parse_diags,
        });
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

    // Third pass: validate each file, and report it.
    let mut reports = Vec::with_capacity(files.len());
    let mut schemas = Vec::new();
    for (i, (f, p)) in files.iter().zip(parsed).enumerate() {
        let namespace = p.segments.join("::");

        let units = match frozen.peek() {
            Some((at, _)) if *at == i => frozen.next().map(|(_, units)| units),
            _ => None,
        };
        let Some(units) = units else {
            reports.push(FileReport {
                path: f.path.clone(),
                namespace,
                ok: false,
                diagnostics: p.parse_diags,
                ir: None,
                units: 0,
            });
            continue;
        };

        // Validated as `comline build` validates it: through the schema's
        // `use`s and the package, which is also what knows the official wire
        // names. `validate` reports warnings through its `Ok` arm - a
        // deprecation, say. Showing those too matches what `comline build`
        // prints; only the `Err` arm means the schema would fail to build.
        let decls = p.decls.as_deref().unwrap_or(&[]);
        let imports = ProjectImports {
            declarations: decls,
            namespace: &p.segments,
            project: &context,
        };
        let (diagnostics, ok) = match validation::validate_with(&units, &imports) {
            Ok(warnings) => (
                warnings
                    .into_iter()
                    .map(|w| validation_diagnostic(&f.source, w))
                    .collect(),
                true,
            ),
            Err(errors) => (
                errors
                    .into_iter()
                    .map(|e| validation_diagnostic(&f.source, e))
                    .collect(),
                false,
            ),
        };

        reports.push(FileReport {
            path: f.path.clone(),
            namespace,
            ok,
            diagnostics,
            ir: Some(format!("{units:#?}")),
            units: units.len(),
        });
        schemas.push((p.segments.join("/"), units));
    }

    // Each parsed file's schema context holds what it froze, as a build's
    // does, for the facts.
    let mut parsed_contexts = context.schema_contexts[own_contexts..].iter();
    for (_, units) in &schemas {
        if let Some(schema) = parsed_contexts.next() {
            *schema.borrow().frozen_schema.borrow_mut() = Some(units.clone());
        }
    }

    Interpreted {
        report: CompileProjectResult { files: reports },
        schemas,
        declared,
        context,
    }
}

/// What [`interpret_project`] makes of the file set.
struct Interpreted {
    /// Per file: diagnostics and IR.
    report: CompileProjectResult,
    /// `(namespace-path, units)` for every file that froze — the shape
    /// `comline-codegen` wants.
    schemas: Vec<(String, Vec<FrozenUnit>)>,
    /// The wire entries the package declares.
    declared: Vec<ConfigUnit>,
    /// The package as a build would hold it, each parsed file's schema
    /// context with its frozen units.
    context: ProjectContext,
}

/// `chat.ids` → `["chat"]`, `wire/frame.ids` → `["wire", "frame"]`. Falls back
/// to `["main"]` for an empty or extension-only name.
fn namespace_segments(path: &str) -> Vec<String> {
    let stem = path.strip_suffix(SCHEMA_EXT).unwrap_or(path);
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

/// One of core's diagnostics as an LSP one. `ValidationError` was folded
/// into the shared `Diagnostic` type, which carries its own severity and a
/// `help` line - so a warning is no longer forced to render as an error,
/// and a "did you mean" suggestion is no longer dropped.
fn validation_diagnostic(source: &str, error: comline_core::diagnostics::Diagnostic) -> Diagnostic {
    use comline_core::diagnostics::Severity;

    let range = error
        .span
        .map(|(start, end)| byte_range_to_lsp_range(source, start, end))
        .unwrap_or_default();
    let severity = error.effective_severity();
    let mut message = if error.context.is_empty() {
        error.message
    } else {
        format!("{} — {}", error.message, error.context)
    };
    if let Some(help) = error.help {
        message = format!("{message} — {help}");
    }
    Diagnostic {
        range,
        severity: Some(match severity {
            Severity::Error => DiagnosticSeverity::ERROR,
            Severity::Warning => DiagnosticSeverity::WARNING,
            Severity::Info => DiagnosticSeverity::INFORMATION,
            Severity::Hint => DiagnosticSeverity::HINT,
        }),
        source: Some("comline".to_string()),
        message,
        ..Default::default()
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
    let frozen = interpret_project(&files).schemas;
    // The request `comline generation` would build, for the facts and the
    // connection; `None` while nothing parses.
    let request = request_for(&files, "rust", "code").ok();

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
/// into every protocol that names none ([`interpret_project`]); an absent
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

/// Hover for the active file, also resolving a struct/enum/protocol/const
/// declared in one of the *other* project files (e.g. via `use other::Thing`)
/// — a flat, first-match name lookup across `files`, not full `use`-scoped
/// resolution (same simplification `describe_project`'s `known` set below
/// already uses for cross-file type references).
#[wasm_bindgen]
pub fn hover(files: JsValue, active_path: &str, line: u32, character: u32) -> JsValue {
    let files: Vec<FileInput> = match serde_wasm_bindgen::from_value(files) {
        Ok(f) => f,
        Err(_) => return to_js(&None::<lsp_types::Hover>),
    };
    let Some(active) = files.iter().find(|f| f.path == active_path) else {
        return to_js(&None::<lsp_types::Hover>);
    };
    let other_files: Vec<(Url, String)> = files
        .iter()
        .filter(|f| f.path != active_path)
        .map(|f| (file_uri(&f.path), f.source.clone()))
        .collect();
    to_js(&hover_h::get_hover_info_with_project(
        &active.source,
        &file_uri(&active.path),
        Position { line, character },
        &other_files,
    ))
}

#[wasm_bindgen]
pub fn completions(source: &str, line: u32, character: u32) -> JsValue {
    to_js(&completion::get_completions(
        source,
        &uri(),
        Position { line, character },
    ))
}

fn to_js<T: Serialize>(value: &T) -> JsValue {
    serde_wasm_bindgen::to_value(value).unwrap_or(JsValue::NULL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_paths_follow_the_clis_rule() {
        for good in ["a.rs", "src/lib.rs", "a/b/c.ts", "..a", "a.."] {
            assert_eq!(check_path(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "./a",
            "a//b",
            "a/",
            "a\\b",
            "c:/x",
            "a/b:c",
            "a\0b",
        ] {
            assert!(check_path(bad).is_err(), "{bad:?}");
        }
    }

    fn response(files: Vec<FileOut>) -> Vec<u8> {
        protocol::encode(&Response::Generate(protocol::Generated {
            files,
            diagnostics: vec![],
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
        let error = checked_files(&response(files), GENERATED_CAP).unwrap_err();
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
        assert_eq!(
            checked_files(&error, GENERATED_CAP).unwrap_err(),
            "the generator: no"
        );
        assert!(checked_files(b"not cbor", GENERATED_CAP)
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

    const WHO: &str = "generator `g.wasm`";

    #[test]
    fn a_description_is_checked_as_the_cli_checks_it() {
        let (p, ir) = (protocol::PROTOCOL_VERSION, protocol::IR_FORMAT);
        let good = description(
            (p, p),
            vec![ir],
            &[("rust", "1.0.0"), ("rust", "1.80.0"), ("rust", "9.0.0")],
        );
        let picked = checked_description(&good, WHO, "rust").unwrap();
        assert_eq!(picked.versions.floor, "1.80.0");

        let error = checked_description(
            &description((7, 7), vec![ir], &[("rust", "1.0.0")]),
            WHO,
            "rust",
        )
        .unwrap_err();
        assert_eq!(
            error,
            format!("{WHO} speaks generator protocol 7, and this playground speaks protocol {p}")
        );
        let error = checked_description(&description((p + 1, p + 3), vec![ir], &[]), WHO, "rust")
            .unwrap_err();
        assert!(
            error.contains(&format!("protocol {} to {}", p + 1, p + 3)),
            "{error}"
        );

        let error = checked_description(
            &description((p, p), vec![ir + 1], &[("rust", "1.0.0")]),
            WHO,
            "rust",
        )
        .unwrap_err();
        assert_eq!(
            error,
            format!(
                "{WHO} reads IR format {}, and this playground writes IR format {ir}",
                ir + 1
            )
        );

        let error = checked_description(
            &description((p, p), vec![ir], &[("go", "1.0")]),
            WHO,
            "rust",
        )
        .unwrap_err();
        assert_eq!(
            error,
            format!("{WHO} doesn't generate `rust`; it offers `go`")
        );

        let error = checked_description(
            &description((p, p), vec![ir], &[("rust", "9.0.0")]),
            WHO,
            "rust",
        )
        .unwrap_err();
        assert_eq!(
            error,
            format!(
                "{WHO} handles `rust` from `9.0.0` on, not `{}`",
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
            checked_description(&error, WHO, "rust").unwrap_err(),
            format!("{WHO} refused to describe itself: no")
        );
        assert!(checked_description(&response(vec![]), WHO, "rust")
            .unwrap_err()
            .contains("with generated files"));
        assert!(checked_description(b"junk", WHO, "rust")
            .unwrap_err()
            .contains("isn't a protocol response"));
    }

    #[test]
    fn the_describe_request_decodes_as_one() {
        let request: Request = protocol::decode(&encode_describe().unwrap()).unwrap();
        assert_eq!(request, Request::describe());
    }

    #[test]
    fn output_over_the_cap_is_refused() {
        let files = vec![
            FileOut {
                path: "a".into(),
                contents: vec![0; 8],
            },
            FileOut {
                path: "b".into(),
                contents: vec![0; 9],
            },
        ];
        let bytes = response(files);
        assert_eq!(checked_files(&bytes, 17).map(|f| f.len()), Ok(2));
        assert!(checked_files(&bytes, 16)
            .unwrap_err()
            .contains("over the 16-byte limit"));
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
            source: "type Handle = string\n\nstruct Account {\n    owner: Handle\n}\n".to_string(),
        }];
        let frozen = interpret_project(&files).schemas;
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
            source: "protocol Chat {\n    function send(text: string) -> bool;\n    function leave();\n}\n\n\
                     protocol Presence {\n    function ping();\n}\n"
                .to_string(),
        }]
    }

    #[test]
    fn a_package_taking_the_defaults_runs_call3_and_handshake2() {
        let interpreted = interpret_project(&chat());
        assert!(
            interpreted.report.files[0].ok,
            "{:?}",
            interpreted.report.files[0].diagnostics
        );
        let (_, units) = &interpreted.schemas[0];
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
            let generated = match target {
                "rust" => comline_codegen_rust::generate_rust(&req),
                _ => comline_codegen_typescript::generate_typescript(&req),
            };
            let files = generated.unwrap_or_else(|e| panic!("{target}: {e:#}"));
            assert!(!files.is_empty(), "{target}");
        }
    }

    #[test]
    fn a_package_off_the_defaults_needs_no_facts() {
        let files = vec![FileInput {
            path: "rpc.ids".to_string(),
            source: "@envelope = \"jsonrpc@1\"\nprotocol Rpc {\n    function ping();\n}\n".to_string(),
        }];
        let req = request_for(&files, "rust", "code").unwrap();
        assert!(req.facts.is_none());
        comline_codegen_rust::generate_rust(&req).unwrap();
    }

    #[test]
    fn the_description_carries_wire_numbers_and_the_handshake2_hello() {
        let req = request_for(&chat(), "rust", "code").unwrap();
        let frozen = interpret_project(&chat()).schemas;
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
}
