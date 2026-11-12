#![cfg_attr(
    not(any(test, target_family = "wasm")),
    allow(dead_code, unused_imports)
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use wasm_junction_core::{ResourceOwnership, Signature, ValType};
use wit_component::{DecodedWasm, decode};
use wit_parser::{
    Function, FunctionKind, Handle, Resolve, Type, TypeDefKind, TypeOwner, WorldItem,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ValueType {
    Bool,
    S8,
    U8,
    S16,
    U16,
    S32,
    U32,
    S64,
    U64,
    F32,
    F64,
    Char,
    String,
    List(Box<ValueType>),
    Tuple(Vec<ValueType>),
    Record(Vec<FieldType>),
    Variant(Vec<CaseType>),
    Enum(Vec<String>),
    Flags(Vec<String>),
    Option(Box<ValueType>),
    Result {
        ok: Option<Box<ValueType>>,
        err: Option<Box<ValueType>>,
    },
    Stream(Box<ValueType>),
    Future,
    Resource(ResourceType),
    Unsupported(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResourceType {
    pub(crate) interface: String,
    pub(crate) name: String,
    pub(crate) ownership: ResourceOwnership,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResourceDefinition {
    pub(crate) interface: String,
    pub(crate) name: String,
    pub(crate) js_name: String,
    pub(crate) constructor: Option<String>,
    pub(crate) methods: Vec<ResourceFunction>,
    pub(crate) statics: Vec<ResourceFunction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResourceFunction {
    pub(crate) wit_name: String,
    pub(crate) js_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FieldType {
    pub(crate) name: String,
    pub(crate) js_name: String,
    pub(crate) ty: ValueType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CaseType {
    pub(crate) name: String,
    pub(crate) ty: Option<ValueType>,
}

impl ValueType {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::S8 => "s8",
            Self::U8 => "u8",
            Self::S16 => "s16",
            Self::U16 => "u16",
            Self::S32 => "s32",
            Self::U32 => "u32",
            Self::S64 => "s64",
            Self::U64 => "u64",
            Self::F32 => "f32",
            Self::F64 => "f64",
            Self::Char => "char",
            Self::String => "string",
            Self::List(_) => "list",
            Self::Tuple(_) => "tuple",
            Self::Record(_) => "record",
            Self::Variant(_) => "variant",
            Self::Enum(_) => "enum",
            Self::Flags(_) => "flags",
            Self::Option(_) => "option",
            Self::Result { .. } => "result",
            Self::Stream(item) if **item == Self::U8 => "stream<u8>",
            Self::Stream(_) => "stream",
            Self::Future => "future",
            Self::Resource(resource) => match resource.ownership {
                ResourceOwnership::Own => "own",
                ResourceOwnership::Borrow => "borrow",
            },
            Self::Unsupported(name) => name,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FunctionType {
    pub(crate) params: Vec<ValueType>,
    pub(crate) result: Option<ValueType>,
}

type FunctionMap<T> = BTreeMap<String, BTreeMap<String, T>>;

#[derive(Clone, Debug, Default)]
pub(crate) struct Signatures {
    imports: FunctionMap<FunctionType>,
    import_aliases: BTreeMap<String, Option<String>>,
    exports: FunctionMap<FunctionType>,
    shared_imports: FunctionMap<Arc<Signature>>,
    shared_exports: FunctionMap<Arc<Signature>>,
    #[cfg(any(test, target_family = "wasm"))]
    resources: Vec<ResourceDefinition>,
}

impl Signatures {
    pub(crate) fn import_signatures(&self) -> Vec<Arc<Signature>> {
        self.shared_imports
            .values()
            .flat_map(BTreeMap::values)
            .cloned()
            .collect()
    }

    pub(crate) fn export_signatures(&self) -> Vec<Arc<Signature>> {
        self.shared_exports
            .values()
            .flat_map(BTreeMap::values)
            .cloned()
            .collect()
    }

    #[cfg(all(test, target_family = "wasm"))]
    pub(crate) fn for_test_import(
        interface: &str,
        function: &str,
        signature: FunctionType,
    ) -> Self {
        let imports = BTreeMap::from([(
            interface.to_owned(),
            BTreeMap::from([(function.to_owned(), signature)]),
        )]);
        Self {
            import_aliases: import_aliases(&imports),
            imports,
            exports: BTreeMap::new(),
            shared_imports: BTreeMap::new(),
            shared_exports: BTreeMap::new(),
            resources: Vec::new(),
        }
    }

    pub(crate) fn from_component(bytes: &[u8]) -> Result<Self, String> {
        let DecodedWasm::Component(resolve, world) = decode(bytes)
            .map_err(|error| format!("could not inspect WebAssembly component: {error:#}"))?
        else {
            return Err("expected a WebAssembly component, found a WIT package".to_owned());
        };
        let imports = collect(&resolve, resolve.worlds[world].imports.iter());
        let shared_imports = collect_shared(&resolve, resolve.worlds[world].imports.iter())?;
        let shared_exports = collect_shared(&resolve, resolve.worlds[world].exports.iter())?;
        Ok(Self {
            import_aliases: import_aliases(&imports),
            imports,
            exports: collect(&resolve, resolve.worlds[world].exports.iter()),
            shared_imports,
            shared_exports,
            #[cfg(any(test, target_family = "wasm"))]
            resources: collect_resources(&resolve, resolve.worlds[world].imports.iter()),
        })
    }

    pub(crate) fn import(
        &self,
        interface: &str,
        function: &str,
    ) -> Result<(&str, &FunctionType), String> {
        if let Some((resolved, functions)) = self.imports.get_key_value(interface)
            && let Some(signature) = functions.get(function)
        {
            return Ok((resolved, signature));
        }
        let Some(resolved) = self.import_aliases.get(interface) else {
            return Err(format!("unknown component import `{interface}.{function}`"));
        };
        let Some(resolved) = resolved else {
            return Err(format!(
                "ambiguous component import interface alias `{interface}`"
            ));
        };
        self.imports
            .get_key_value(resolved)
            .and_then(|(resolved, functions)| {
                functions
                    .get(function)
                    .map(|signature| (resolved.as_str(), signature))
            })
            .ok_or_else(|| format!("unknown component import `{interface}.{function}`"))
    }

    pub(crate) fn export(&self, interface: &str, function: &str) -> Option<&FunctionType> {
        self.exports.get(interface)?.get(function)
    }

    pub(crate) fn import_signature(
        &self,
        interface: &str,
        function: &str,
    ) -> Option<Arc<Signature>> {
        self.shared_imports.get(interface)?.get(function).cloned()
    }

    pub(crate) fn export_signature(
        &self,
        interface: &str,
        function: &str,
    ) -> Option<Arc<Signature>> {
        self.shared_exports.get(interface)?.get(function).cloned()
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn resources(&self) -> &[ResourceDefinition] {
        &self.resources
    }
}

#[cfg(any(test, target_family = "wasm"))]
fn collect_resources<'a>(
    resolve: &Resolve,
    items: impl Iterator<Item = (&'a wit_parser::WorldKey, &'a WorldItem)>,
) -> Vec<ResourceDefinition> {
    let mut definitions = Vec::new();
    for (key, item) in items {
        let WorldItem::Interface { id, .. } = item else {
            continue;
        };
        let interface = resolve.name_world_key(key);
        for (name, resource) in &resolve.interfaces[*id].types {
            if !matches!(resolve.types[*resource].kind, TypeDefKind::Resource) {
                continue;
            }
            let mut definition = ResourceDefinition {
                interface: interface.clone(),
                name: name.clone(),
                js_name: upper_camel(name),
                constructor: None,
                methods: Vec::new(),
                statics: Vec::new(),
            };
            for function in resolve.interfaces[*id].functions.values() {
                if function.kind.resource() != Some(*resource) {
                    continue;
                }
                let descriptor = ResourceFunction {
                    wit_name: function.name.clone(),
                    js_name: js_name(function.item_name()),
                };
                match function.kind {
                    FunctionKind::Constructor(_) => {
                        definition.constructor = Some(function.name.clone());
                    }
                    FunctionKind::Method(_) | FunctionKind::AsyncMethod(_) => {
                        definition.methods.push(descriptor);
                    }
                    FunctionKind::Static(_) | FunctionKind::AsyncStatic(_) => {
                        definition.statics.push(descriptor);
                    }
                    FunctionKind::Freestanding | FunctionKind::AsyncFreestanding => {}
                }
            }
            definitions.push(definition);
        }
    }
    definitions
}

fn import_aliases(imports: &FunctionMap<FunctionType>) -> BTreeMap<String, Option<String>> {
    let mut aliases: BTreeMap<String, Option<String>> = BTreeMap::new();
    for interface in imports.keys() {
        let Some((base, _)) = interface.split_once('@') else {
            continue;
        };
        aliases
            .entry(base.to_owned())
            .and_modify(|resolved| {
                if resolved.as_ref() != Some(interface) {
                    *resolved = None;
                }
            })
            .or_insert_with(|| Some(interface.clone()));
    }
    aliases
}

fn collect_shared<'a>(
    resolve: &Resolve,
    items: impl Iterator<Item = (&'a wit_parser::WorldKey, &'a WorldItem)>,
) -> Result<FunctionMap<Arc<Signature>>, String> {
    let mut signatures: FunctionMap<Arc<Signature>> = BTreeMap::new();
    for (key, item) in items {
        let WorldItem::Interface { id, .. } = item else {
            continue;
        };
        let interface = resolve.name_world_key(key);
        for (name, function) in &resolve.interfaces[*id].functions {
            let params = function
                .params
                .iter()
                .map(|param| {
                    Ok((
                        Arc::from(param.name.as_str()),
                        shared_type(resolve, param.ty)?,
                    ))
                })
                .collect::<Result<Vec<_>, String>>()?;
            let result = function
                .result
                .map(|ty| shared_type(resolve, ty))
                .transpose()?;
            signatures.entry(interface.clone()).or_default().insert(
                name.clone(),
                Arc::new(Signature::new(
                    interface.as_str(),
                    name.as_str(),
                    function.kind.is_async(),
                    params,
                    result,
                )),
            );
        }
    }
    Ok(signatures)
}

fn shared_type(resolve: &Resolve, ty: Type) -> Result<ValType, String> {
    Ok(match ty {
        Type::Bool => ValType::Bool,
        Type::S8 => ValType::S8,
        Type::U8 => ValType::U8,
        Type::S16 => ValType::S16,
        Type::U16 => ValType::U16,
        Type::S32 => ValType::S32,
        Type::U32 => ValType::U32,
        Type::S64 => ValType::S64,
        Type::U64 => ValType::U64,
        Type::F32 => ValType::F32,
        Type::F64 => ValType::F64,
        Type::Char => ValType::Char,
        Type::String => ValType::String,
        Type::ErrorContext => return Err("unsupported component value type `error-context`".into()),
        Type::Id(id) => shared_type_kind(resolve, &resolve.types[id].kind)?,
    })
}

fn shared_type_kind(resolve: &Resolve, kind: &TypeDefKind) -> Result<ValType, String> {
    Ok(match kind {
        TypeDefKind::Type(ty) => return shared_type(resolve, *ty),
        TypeDefKind::List(ty) => ValType::List(Box::new(shared_type(resolve, *ty)?)),
        TypeDefKind::Tuple(tuple) => ValType::Tuple(
            tuple
                .types
                .iter()
                .map(|ty| shared_type(resolve, *ty))
                .collect::<Result<_, _>>()?,
        ),
        TypeDefKind::Record(record) => ValType::Record(
            record
                .fields
                .iter()
                .map(|field| {
                    Ok((
                        Arc::from(field.name.as_str()),
                        shared_type(resolve, field.ty)?,
                    ))
                })
                .collect::<Result<_, String>>()?,
        ),
        TypeDefKind::Variant(variant) => ValType::Variant(
            variant
                .cases
                .iter()
                .map(|case| {
                    Ok((
                        Arc::from(case.name.as_str()),
                        case.ty.map(|ty| shared_type(resolve, ty)).transpose()?,
                    ))
                })
                .collect::<Result<_, String>>()?,
        ),
        TypeDefKind::Enum(value) => ValType::Enum(
            value
                .cases
                .iter()
                .map(|case| Arc::from(case.name.as_str()))
                .collect(),
        ),
        TypeDefKind::Flags(value) => ValType::Flags(
            value
                .flags
                .iter()
                .map(|flag| Arc::from(flag.name.as_str()))
                .collect(),
        ),
        TypeDefKind::Option(ty) => ValType::Option(Box::new(shared_type(resolve, *ty)?)),
        TypeDefKind::Result(result) => ValType::Result {
            ok: result
                .ok
                .map(|ty| shared_type(resolve, ty).map(Box::new))
                .transpose()?,
            err: result
                .err
                .map(|ty| shared_type(resolve, ty).map(Box::new))
                .transpose()?,
        },
        TypeDefKind::Handle(handle) => shared_resource_type(resolve, *handle)?,
        TypeDefKind::Stream(item) => ValType::Stream(
            item.map(|ty| shared_type(resolve, ty).map(Box::new))
                .transpose()?,
        ),
        TypeDefKind::Future(item) => ValType::Future(
            item.map(|ty| shared_type(resolve, ty).map(Box::new))
                .transpose()?,
        ),
        kind => {
            return Err(format!(
                "unsupported component value type `{}`",
                kind.as_str()
            ));
        }
    })
}

fn shared_resource_type(resolve: &Resolve, handle: Handle) -> Result<ValType, String> {
    let ValueType::Resource(resource) = resource_type(resolve, handle) else {
        return Err("unsupported component value type `resource`".to_owned());
    };
    Ok(ValType::Resource {
        interface: Arc::from(resource.interface),
        name: Arc::from(resource.name),
        ownership: resource.ownership,
    })
}

fn collect<'a>(
    resolve: &Resolve,
    items: impl Iterator<Item = (&'a wit_parser::WorldKey, &'a WorldItem)>,
) -> FunctionMap<FunctionType> {
    let mut signatures: FunctionMap<FunctionType> = BTreeMap::new();
    for (key, item) in items {
        let WorldItem::Interface { id, .. } = item else {
            continue;
        };
        let interface = resolve.name_world_key(key);
        for (name, function) in &resolve.interfaces[*id].functions {
            signatures
                .entry(interface.clone())
                .or_default()
                .insert(name.clone(), function_type(resolve, function));
        }
    }
    signatures
}

fn function_type(resolve: &Resolve, function: &Function) -> FunctionType {
    FunctionType {
        params: function
            .params
            .iter()
            .map(|param| value_type(resolve, param.ty))
            .collect(),
        result: function.result.map(|ty| value_type(resolve, ty)),
    }
}

fn value_type(resolve: &Resolve, ty: Type) -> ValueType {
    match ty {
        Type::Bool => ValueType::Bool,
        Type::S8 => ValueType::S8,
        Type::U8 => ValueType::U8,
        Type::S16 => ValueType::S16,
        Type::U16 => ValueType::U16,
        Type::S32 => ValueType::S32,
        Type::U32 => ValueType::U32,
        Type::S64 => ValueType::S64,
        Type::U64 => ValueType::U64,
        Type::String => ValueType::String,
        Type::Id(id) => match &resolve.types[id].kind {
            TypeDefKind::Type(ty) => value_type(resolve, *ty),
            TypeDefKind::List(ty) => ValueType::List(Box::new(value_type(resolve, *ty))),
            TypeDefKind::Tuple(tuple) => ValueType::Tuple(
                tuple
                    .types
                    .iter()
                    .map(|ty| value_type(resolve, *ty))
                    .collect(),
            ),
            TypeDefKind::Record(record) => ValueType::Record(
                record
                    .fields
                    .iter()
                    .map(|field| FieldType {
                        name: field.name.clone(),
                        js_name: js_name(&field.name),
                        ty: value_type(resolve, field.ty),
                    })
                    .collect(),
            ),
            TypeDefKind::Variant(variant) => ValueType::Variant(
                variant
                    .cases
                    .iter()
                    .map(|case| CaseType {
                        name: case.name.clone(),
                        ty: case.ty.map(|ty| value_type(resolve, ty)),
                    })
                    .collect(),
            ),
            TypeDefKind::Enum(value) => {
                ValueType::Enum(value.cases.iter().map(|case| case.name.clone()).collect())
            }
            TypeDefKind::Flags(value) => {
                ValueType::Flags(value.flags.iter().map(|flag| flag.name.clone()).collect())
            }
            TypeDefKind::Option(ty) => ValueType::Option(Box::new(value_type(resolve, *ty))),
            TypeDefKind::Result(result) => ValueType::Result {
                ok: result.ok.map(|ty| Box::new(value_type(resolve, ty))),
                err: result.err.map(|ty| Box::new(value_type(resolve, ty))),
            },
            TypeDefKind::Stream(Some(ty)) => ValueType::Stream(Box::new(value_type(resolve, *ty))),
            TypeDefKind::Future(_) => ValueType::Future,
            TypeDefKind::Handle(handle) => resource_type(resolve, *handle),
            kind => ValueType::Unsupported(kind.as_str()),
        },
        Type::F32 => ValueType::F32,
        Type::F64 => ValueType::F64,
        Type::Char => ValueType::Char,
        Type::ErrorContext => ValueType::Unsupported("error-context"),
    }
}

fn resource_type(resolve: &Resolve, handle: Handle) -> ValueType {
    let (mut resource, ownership) = match handle {
        Handle::Own(resource) => (resource, ResourceOwnership::Own),
        Handle::Borrow(resource) => (resource, ResourceOwnership::Borrow),
    };
    while let TypeDefKind::Type(Type::Id(alias)) = &resolve.types[resource].kind {
        resource = *alias;
    }
    let definition = &resolve.types[resource];
    let TypeOwner::Interface(owner) = definition.owner else {
        return ValueType::Unsupported("resource");
    };
    match (resolve.id_of(owner), definition.name.clone()) {
        (Some(interface), Some(name)) => ValueType::Resource(ResourceType {
            interface,
            name,
            ownership,
        }),
        _ => ValueType::Unsupported("resource"),
    }
}

fn upper_camel(name: &str) -> String {
    let mut uppercase = true;
    name.chars()
        .filter_map(|character| {
            if character == '-' {
                uppercase = true;
                None
            } else if uppercase {
                uppercase = false;
                Some(character.to_ascii_uppercase())
            } else {
                Some(character)
            }
        })
        .collect()
}

pub(crate) fn js_name(name: &str) -> String {
    let mut uppercase = false;
    name.chars()
        .filter_map(|character| {
            if character == '-' {
                uppercase = true;
                None
            } else if uppercase {
                uppercase = false;
                Some(character.to_ascii_uppercase())
            } else {
                Some(character)
            }
        })
        .collect()
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Poll, Wake, Waker};
    use wasm_junction::__engine::Engine as _;
    use wit_component::{ComponentEncoder, StringEncoding, dummy_module, embed_component_metadata};
    use wit_parser::ManglingAndAbi;

    mod bindings {
        wasm_junction::bindgen!({
            path: "test-fixtures/signatures/wit",
            interfaces: ["test:signatures/probe@1.0.0"]
        });
    }

    fn component_bytes(wit: &str, world_name: &str) -> Vec<u8> {
        let mut resolve = Resolve::default();
        let package = resolve.push_str("fixture.wit", wit).unwrap();
        let world = resolve.select_world(&[package], Some(world_name)).unwrap();
        let mut module = dummy_module(&resolve, world, ManglingAndAbi::Standard32);
        embed_component_metadata(&mut module, &resolve, world, StringEncoding::UTF8).unwrap();
        ComponentEncoder::default()
            .module(&module)
            .unwrap()
            .validate(true)
            .encode()
            .unwrap()
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        struct ThreadWaker(std::thread::Thread);

        impl Wake for ThreadWaker {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        let mut future = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    #[test]
    fn collects_every_plain_fixture_type() {
        let signatures =
            Signatures::from_component(wasm_junction_conformance::component()).unwrap();
        let echo = signatures
            .export(wasm_junction_conformance::SUMMARIZER, "echo")
            .unwrap();
        let ValueType::Record(fields) = &echo.params[0] else {
            panic!("echo did not accept the note record")
        };
        assert_eq!(fields[2].js_name, "signed8");
        assert!(matches!(fields[10].ty, ValueType::F32));
        assert!(matches!(fields[11].ty, ValueType::F64));
        assert!(matches!(fields[12].ty, ValueType::Char));
        assert!(matches!(fields[13].ty, ValueType::List(_)));
        assert!(matches!(fields[14].ty, ValueType::Tuple(_)));
        assert!(matches!(fields[15].ty, ValueType::Variant(_)));
        assert!(matches!(fields[16].ty, ValueType::Enum(_)));
        assert!(matches!(fields[17].ty, ValueType::Flags(_)));
        assert!(matches!(fields[18].ty, ValueType::Option(_)));
        assert!(matches!(fields[19].ty, ValueType::Result { .. }));
        assert_eq!(echo.result.as_ref(), echo.params.first());
    }

    #[test]
    fn collects_byte_stream_types() {
        let signatures =
            Signatures::from_component(wasm_junction_conformance::stream_component()).unwrap();
        assert_eq!(
            signatures
                .export(wasm_junction_conformance::STREAM_PROBE, "accept")
                .unwrap()
                .params,
            [ValueType::Stream(Box::new(ValueType::U8))]
        );
    }

    #[test]
    fn refuses_an_ambiguous_unversioned_import_alias() {
        let imports = BTreeMap::from([
            (
                "example:notes/api@1.0.0".to_owned(),
                BTreeMap::from([(
                    "read".to_owned(),
                    FunctionType {
                        params: Vec::new(),
                        result: None,
                    },
                )]),
            ),
            (
                "example:notes/api@2.0.0".to_owned(),
                BTreeMap::from([(
                    "read".to_owned(),
                    FunctionType {
                        params: Vec::new(),
                        result: None,
                    },
                )]),
            ),
        ]);
        let signatures = Signatures {
            import_aliases: import_aliases(&imports),
            imports,
            exports: BTreeMap::new(),
            shared_imports: BTreeMap::new(),
            shared_exports: BTreeMap::new(),
            resources: Vec::new(),
        };

        let error = signatures.import("example:notes/api", "read").unwrap_err();
        assert_eq!(
            error,
            "ambiguous component import interface alias `example:notes/api`"
        );
        assert!(signatures.import("example:notes/api@1.0.0", "read").is_ok());
        assert!(signatures.import("example:notes/api@2.0.0", "read").is_ok());
    }

    #[test]
    fn shared_record_keeps_a_nested_future_payload() {
        let bytes = component_bytes(
            "package example:nested@1.0.0;
             interface notes {
               record pending-note { title: string, body: future<string> }
               inspect: func(note: pending-note) -> result<pending-note, string>;
             }
             world plugin { export notes; }",
            "plugin",
        );
        let signatures = Signatures::from_component(&bytes).unwrap();
        let signature = signatures
            .export_signature("example:nested/notes@1.0.0", "inspect")
            .unwrap();
        let ValType::Record(fields) = &signature.params()[0].1 else {
            panic!("inspect did not accept a record")
        };
        assert_eq!(
            fields[1].1,
            ValType::Future(Some(Box::new(ValType::String)))
        );
    }

    #[test]
    fn engines_and_bindgen_extract_the_same_signature() {
        let wit = include_str!("../test-fixtures/signatures/wit/world.wit");
        let bytes = component_bytes(wit, "fixture");
        let interface = "test:signatures/probe@1.0.0";

        let jco = Signatures::from_component(&bytes)
            .unwrap()
            .export_signature(interface, "inspect")
            .unwrap();
        let engine = wasm_junction_wasmtime::WasmtimeEngine::new().unwrap();
        let compiled = block_on(engine.compile(Arc::from(bytes))).unwrap();
        let wasmtime = compiled.export_signature(interface, "inspect").unwrap();
        let generated = bindings::probe::call::Inspect::signature();

        assert!(jco.matches(&wasmtime, str::eq));
        assert!(jco.matches(&generated, str::eq));
        let ValType::Resource { name, .. } = &jco.params()[0].1 else {
            panic!("inspect did not accept a resource")
        };
        assert_eq!(name.as_ref(), "session");
        let Some(ValType::Result { ok: Some(ok), .. }) = jco.result() else {
            panic!("inspect did not return a result")
        };
        let ValType::Record(fields) = ok.as_ref() else {
            panic!("the result payload was not a record")
        };
        assert!(matches!(fields[1].1, ValType::List(_)));
        assert!(matches!(fields[2].1, ValType::Flags(_)));
        let future_interface = "test:signatures/future-probe@1.0.0";
        let jco_future = Signatures::from_component(&component_bytes(wit, "fixture"))
            .unwrap()
            .export_signature(future_interface, "inspect-future")
            .unwrap();
        let wasmtime_future = compiled
            .export_signature(future_interface, "inspect-future")
            .unwrap();
        assert!(jco_future.matches(&wasmtime_future, str::eq));
        let ValType::Record(fields) = &jco_future.params()[0].1 else {
            panic!("inspect-future did not accept a record")
        };
        assert!(matches!(fields[1].1, ValType::Future(Some(_))));
    }

    #[test]
    fn collects_resource_ownership() {
        let signatures =
            Signatures::from_component(wasm_junction_conformance::resource_component()).unwrap();
        let constructor = signatures
            .import("example:resources/host@1.0.0", "[constructor]session")
            .unwrap()
            .1;
        let Some(ValueType::Resource(resource)) = &constructor.result else {
            panic!("constructor did not return a resource")
        };
        assert_eq!(resource.interface, "example:resources/host@1.0.0");
        assert_eq!(resource.name, "session");
        assert_eq!(resource.ownership, ResourceOwnership::Own);
        let inspect = signatures
            .export("example:resources/client@1.0.0", "inspect")
            .unwrap();
        let ValueType::Resource(resource) = &inspect.params[0] else {
            panic!("inspect did not borrow a resource")
        };
        assert_eq!(resource.interface, "example:resources/host@1.0.0");
        let session = &signatures.resources[0];
        assert_eq!(session.js_name, "Session");
        assert_eq!(session.constructor.as_deref(), Some("[constructor]session"));
        assert_eq!(session.methods[0].js_name, "profile");
        assert_eq!(session.methods[0].wit_name, "[method]session.profile");
    }
}
