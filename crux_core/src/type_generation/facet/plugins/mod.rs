//! The `EmitterPlugin`s Crux adds on top of facet-generate's
//! [`BincodePlugin`](facet_generate::generation::bincode::BincodePlugin).
//!
//! * [`OperationKindPlugin`] emits the `OperationKind` type and the accessor that
//!   answers "how many times does the shell resolve this effect?".
//! * [`EffectHandlerPlugin`] emits `EffectSink`, `EffectHandler` and
//!   `EffectDispatcher` — a shell writes the handler, the dispatcher does the
//!   resolving.
//! * [`CorePlugin`] emits `CoreBridge` and `Core` — the loop that carries
//!   events into the core, requests out of it, and the view back to the shell.
//!
//! They write everything through the `after_type` hook of two containers.
//!
//! * After the root effect enum (see [`Matched`]), in the module of the
//!   effect, they write the declarations that name only the effect and its
//!   operations: `OperationKind`, `EffectSink`, `EffectHandler` and
//!   `EffectDispatcher` with its `dispatch(effect, id)` entry point.
//! * After `Request` (see [`RequestSite`]), in the module of `Request`, they
//!   write the declarations that name `Request` or `Requests`: the
//!   `dispatch(request)` entry point, `CoreBridge` and `Core`.
//!
//! The two modules are one module when the effect is in ROOT. A package keeps
//! its effect in a namespace, but `Request` is always in ROOT, and the module of
//! the effect cannot refer to ROOT.
//!
//! The one exception is C#, where the operation-kind accessor is a property
//! *inside* the `Effect` record and so goes through `type_body`. The emitter
//! does not declare the record `partial`, so it cannot be re-opened from
//! outside.

mod core;
mod handler;
mod operation_kind;
#[cfg(test)]
mod tests;

use std::io;

use facet_generate::{
    generation::{
        CodeGeneratorConfig,
        plugin::{EmitContext, Requalify},
        typescript,
    },
    reflection::format::{
        ContainerFormat, Format, FormatHolder as _, QualifiedTypeName, VariantFormat,
    },
};
use heck::ToLowerCamelCase;

pub(super) use core::{CorePlugin, FFI_BRIDGE_FILE};
pub(super) use handler::{CSHARP_DISPATCH_EXTENSIONS, EffectHandlerPlugin};
pub(super) use operation_kind::OperationKindPlugin;

use super::{EffectMeta, EffectVariantMeta};
use crate::OperationKind;

/// The generated Swift package manifest does not declare platforms, so it
/// defaults to a deployment target older than Swift concurrency. Requests are
/// dispatched in a `Task`, so the generated API has to say when it is
/// available.
pub const SWIFT_AVAILABILITY: &str = "@available(macOS 10.15, iOS 13.0, tvOS 13.0, watchOS 6.0, *)";

/// `Core` publishes its view model through the `Observation` framework, which
/// arrived later than Swift concurrency, so it alone carries a higher bar than
/// [`SWIFT_AVAILABILITY`].
pub const SWIFT_OBSERVABLE_AVAILABILITY: &str =
    "@available(macOS 14.0, iOS 17.0, tvOS 17.0, watchOS 10.0, *)";

/// One variant of an effect enum, as the plugins see it: the registry's view
/// of the variant (its emitted name and payload type) paired with what the
/// operation declared.
#[derive(Debug, Clone)]
pub struct Variant<'a> {
    /// The variant name the emitters use, after any rename.
    pub name: &'a str,
    /// The kind the operation declares, or `None` for a legacy operation whose
    /// kind is decided by the call site.
    pub kind: Option<OperationKind>,
    /// The type the request resolves with, in the emitter's spelling. `None`
    /// for a notification.
    pub output: Option<Format>,
    /// The operation type the variant carries, from the registry the emitter
    /// has already respelled.
    pub operation: &'a Format,
    /// Whether the operation is `crux_core::render::RenderOperation`, which the
    /// generated `Core` handles itself.
    pub render: bool,
    /// The doc comment of the operation type, which the handler method
    /// carries.
    pub doc: &'a [String],
    /// SPIKE: nested effects. The registry name of the child effect's FFI
    /// enum, if the variant is marked `#[effect(nested)]`. Then `operation` is
    /// the child effect enum, and `kind` and `output` are `None`.
    pub nested: Option<&'a QualifiedTypeName>,
}

/// The effect enum a plugin hook was called for.
#[derive(Debug)]
pub struct Matched<'a> {
    /// The effect enum's emitted name.
    pub name: &'a str,
    /// The registry name of the effect enum. A module other than the module
    /// of the effect uses it to spell the names of the handler API (see
    /// [`beside_effect`]).
    pub effect: &'a QualifiedTypeName,
    /// Whether this is the first registered effect. The `OperationKind` type and
    /// the handler API use fixed names, so they are emitted only once per
    /// generated package.
    pub primary: bool,
    /// SPIKE: nested effects. Whether no earlier registered effect is in the
    /// same namespace. The Swift plugins emit the fixed names (`OperationKind`
    /// and the handler API) once in each namespace that has an effect.
    pub first_in_namespace: bool,
    pub variants: Vec<Variant<'a>>,
}

/// Pair the container being emitted with the effect metadata recorded for it,
/// or `None` if this container is not a registered effect enum.
///
/// Every variant has to line up — the generated `switch` is exhaustive, so a
/// half-understood effect is worse than none at all.
///
/// The container's name is still in registry spelling, as the effect metadata
/// is, so that is what they are compared in. Each output, recorded during
/// reflection, is respelled for `Language` here, once.
pub fn matched<'a, Language: Requalify>(
    effects: &'a [EffectMeta],
    ctx: &EmitContext<'a>,
) -> Option<Matched<'a>> {
    match_effect::<Language>(
        effects,
        ctx.container.name,
        ctx.container.format,
        ctx.config,
    )
}

/// [`matched`] for the effect enum with the registry name `name` and the
/// format `format`, with each output respelled for the module that `config`
/// describes.
fn match_effect<'a, Language: Requalify>(
    effects: &'a [EffectMeta],
    name: &'a QualifiedTypeName,
    format: &'a ContainerFormat,
    config: &CodeGeneratorConfig,
) -> Option<Matched<'a>> {
    let index = effects.iter().position(|e| &e.effect == name)?;
    let ContainerFormat::Enum(registry_variants, _, _) = format else {
        return None;
    };

    let recorded = &effects[index].variants;
    if recorded.len() != registry_variants.len() {
        return None;
    }

    let mut variants = Vec::with_capacity(recorded.len());
    for meta in recorded {
        let named = registry_variants.get(&u32::try_from(meta.index).ok()?)?;
        let VariantFormat::NewType(operation) = &named.value else {
            return None;
        };
        variants.push(Variant {
            name: named.name.as_str(),
            kind: meta.kind,
            output: output_of(meta).map(|format| {
                let mut format = format.clone();
                Language::requalify_format(config, &mut format);
                format
            }),
            operation: operation.as_ref(),
            render: meta.render,
            doc: &meta.doc,
            nested: meta.nested.as_ref(),
        });
    }

    let namespace = &effects[index].effect.namespace;
    Some(Matched {
        name: name.name.as_str(),
        effect: &effects[index].effect,
        primary: index == 0,
        first_in_namespace: !effects[..index]
            .iter()
            .any(|effect| &effect.effect.namespace == namespace),
        variants,
    })
}

/// Where the plugins write the declarations that name `Request`: after the
/// `Request` struct, in its module.
///
/// `Request` is in ROOT. The root effect can be in a namespace, and the module
/// of a namespace cannot refer to ROOT. Thus `Core`, `CoreBridge` and the
/// `dispatch(request)` entry point go in the module of `Request`, and the
/// module of the effect has only the declarations that do not name `Request`.
#[derive(Debug, Clone)]
pub struct RequestSite {
    /// The registry name of `Request`.
    pub request: QualifiedTypeName,
    /// The registry name of the root effect enum.
    pub effect: QualifiedTypeName,
    /// The format of the root effect enum, in registry spelling.
    pub format: ContainerFormat,
}

impl RequestSite {
    /// Whether the module that `config` describes is the module of `Request`.
    pub fn is_module(&self, config: &CodeGeneratorConfig) -> bool {
        config.generates(&self.request)
    }

    /// Calls `emit` with the root effect if the container of `ctx` is
    /// `Request`, and does nothing for any other container.
    ///
    /// The formats of the effect are respelled for the module of `Request`, as
    /// the generator respells the formats of the containers of the module.
    pub fn emit<Language: Requalify>(
        &self,
        effects: &[EffectMeta],
        ctx: &EmitContext,
        emit: impl FnOnce(&Matched<'_>) -> io::Result<()>,
    ) -> io::Result<()> {
        if ctx.container.name != &self.request {
            return Ok(());
        }
        let mut format = self.format.clone();
        format.visit_mut(&mut |format| {
            if let Format::TypeName(name) = format {
                *name = Language::requalify(ctx.config, name);
            }
        });
        match_effect::<Language>(effects, &self.effect, &format, ctx.config)
            .filter(|m| m.primary)
            .map_or(Ok(()), |m| emit(&m))
    }
}

/// The spelling of `name`, a declaration of the handler API in the module of
/// the effect enum `effect`, from the module that `config` describes.
///
/// In the module of the effect, the name is bare. In another module, the
/// name is qualified as `Language` qualifies a type of the namespace of the
/// effect, for example `Feature.EffectHandler` in Swift. `render` is the
/// `render_type` function of `Language`.
pub fn beside_effect<Language: Requalify>(
    config: &CodeGeneratorConfig,
    effect: &QualifiedTypeName,
    name: &str,
    render: impl FnOnce(&Format, &CodeGeneratorConfig) -> String,
) -> String {
    if config.generates(effect) {
        return name.to_string();
    }
    let name = QualifiedTypeName {
        namespace: effect.namespace.clone(),
        name: name.to_string(),
    };
    render(
        &Format::TypeName(Language::requalify(config, &name)),
        config,
    )
}

/// The output format to generate a signature from.
///
/// A notification is never resolved, and an operation that declares no kind is
/// resolved by the shell with bytes it produces itself, so neither has an
/// output the generated API names.
const fn output_of(meta: &EffectVariantMeta) -> Option<&Format> {
    match (&meta.output, meta.kind) {
        (Some(format), Some(OperationKind::Request | OperationKind::Stream)) => Some(format),
        _ => None,
    }
}

/// The output format of each request and stream of `effect`, once each, in
/// registry spelling.
///
/// The generated dispatcher serializes each of these formats. A module must
/// declare what a format needs (for example, the TypeScript `Optional` alias
/// and the bincode helpers for an option), even if no type of the module has
/// a field of that format. Each type name in a format is a registered type,
/// because the outputs were reflected into the registry in which the effect
/// was recorded.
pub fn output_formats(effect: &EffectMeta) -> Vec<Format> {
    let mut formats: Vec<Format> = Vec::new();
    for format in effect.variants.iter().filter_map(output_of) {
        if !formats.contains(format) {
            formats.push(format.clone());
        }
    }
    formats
}

/// The lower-camel-cased form the Kotlin, Swift and TypeScript emitters use
/// for a member derived from a type or variant name.
pub fn lower_camel(name: &str) -> String {
    name.to_lower_camel_case()
}

/// Whether the dispatcher will serialize an output, which is what needs a
/// serializer imported.
pub fn serializes_output(effects: &[EffectMeta]) -> bool {
    effects.first().is_some_and(|effect| {
        effect.variants.iter().any(|variant| {
            matches!(
                variant.kind,
                Some(OperationKind::Request | OperationKind::Stream)
            )
        })
    })
}

/// Where the TypeScript bincode runtime lives: `./bincode`, or the
/// [`import_path`](typescript::import_path) of the external package for the
/// `bincode` namespace. The import then agrees with the dependency in
/// `package.json`.
pub fn bincode_import_path(config: &CodeGeneratorConfig) -> String {
    config
        .external_packages()
        .get("bincode")
        .map_or_else(|| "./bincode".to_string(), typescript::import_path)
}

impl<'a> Matched<'a> {
    /// The variant carrying `RenderOperation`, if the effect has one.
    ///
    /// The generated `Core` is only emitted for an effect that has one, since
    /// its whole job is to own the view loop.
    pub fn render_variant(&self) -> Option<&Variant<'a>> {
        self.variants.iter().find(|variant| variant.render)
    }
}

impl Variant<'_> {
    /// Whether the shell resolves this request exactly once with a typed
    /// output.
    pub const fn is_request(&self) -> bool {
        matches!(self.kind, Some(OperationKind::Request))
    }

    /// Whether the shell resolves this request many times with a typed output.
    pub const fn is_stream(&self) -> bool {
        matches!(self.kind, Some(OperationKind::Stream))
    }

    /// Whether the operation leaves the kind to the call site, so the shell
    /// gets the raw request id and resolves it by hand.
    ///
    /// SPIKE: nested effects. A nested variant has no kind either, but it is
    /// not a legacy operation: it holds a child effect.
    pub const fn is_legacy(&self) -> bool {
        self.kind.is_none() && self.nested.is_none()
    }
}
