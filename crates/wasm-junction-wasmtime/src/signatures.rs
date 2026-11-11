use std::collections::BTreeMap;
use std::sync::Arc;

#[cfg(feature = "wasi")]
use wasm_junction_core::interfaces_compatible;
use wasm_junction_core::{ResourceOwnership, Signature, ValType};
use wasmtime::Engine;
use wasmtime::component::types::{ComponentExtern, ComponentItem};
use wasmtime::component::{Component, ResourceType, Type};

pub(crate) type SignatureMap = BTreeMap<Arc<str>, BTreeMap<Arc<str>, Arc<Signature>>>;

pub(crate) fn signature(
    signatures: &SignatureMap,
    interface: &str,
    function: &str,
) -> Option<Arc<Signature>> {
    signatures.get(interface)?.get(function).cloned()
}

pub(crate) fn all_signatures(signatures: &SignatureMap) -> Vec<Arc<Signature>> {
    signatures
        .values()
        .flat_map(BTreeMap::values)
        .cloned()
        .collect()
}

fn insert_signature(signatures: &mut SignatureMap, signature: Arc<Signature>) {
    signatures
        .entry(signature.interface_arc())
        .or_default()
        .insert(signature.function_arc(), signature);
}

pub(crate) struct ComponentSignatures {
    pub(crate) imports: SignatureMap,
    pub(crate) exports: SignatureMap,
}

pub(crate) fn collect(
    component: &Component,
    engine: &Engine,
) -> Result<ComponentSignatures, String> {
    let component_type = component.component_type();
    let imports = component_type.imports(engine).collect::<Vec<_>>();
    let exports = component_type.exports(engine).collect::<Vec<_>>();
    let imported_resources = collect_resources(&imports, engine);
    let resources = imported_resources
        .iter()
        .cloned()
        .chain(collect_resources(&exports, engine))
        .collect::<Vec<_>>();
    let mut import_signatures = collect_functions(&imports, engine, &resources)?;
    for (_, interface, name) in imported_resources
        .into_iter()
        .filter(|(_, interface, _)| interface.starts_with("wasi:"))
    {
        insert_signature(&mut import_signatures, wasi_drop_signature(interface, name));
    }
    add_wasi_aliases(&mut import_signatures);
    Ok(ComponentSignatures {
        imports: import_signatures,
        exports: collect_functions(&exports, engine, &resources)?,
    })
}

fn wasi_drop_signature(interface: Arc<str>, name: Arc<str>) -> Arc<Signature> {
    let function: Arc<str> = Arc::from(format!("[drop]{name}"));
    Arc::new(Signature::new(
        interface.clone(),
        function,
        false,
        [(
            Arc::from("self"),
            ValType::Resource {
                interface,
                name,
                ownership: ResourceOwnership::Own,
            },
        )],
        None,
    ))
}

#[cfg(feature = "wasi")]
fn add_wasi_aliases(signatures: &mut SignatureMap) {
    let provided = provided_wasi_interfaces();
    let declared = all_signatures(signatures);
    for signature in declared {
        for interface in provided
            .iter()
            .copied()
            .filter(|interface| interfaces_compatible(signature.interface(), interface))
        {
            insert_signature(
                signatures,
                Arc::new(Signature::new(
                    interface,
                    signature.function_arc(),
                    signature.is_async(),
                    signature
                        .params()
                        .iter()
                        .map(|(name, ty)| (name.clone(), rebase_type(ty, &provided))),
                    signature.result().map(|ty| rebase_type(ty, &provided)),
                )),
            );
        }
    }
}

#[cfg(feature = "wasi")]
fn rebase_type(ty: &ValType, provided: &[&str]) -> ValType {
    ty.map_resources(|resource| {
        provided
            .iter()
            .find(|candidate| interfaces_compatible(resource, candidate))
            .map_or_else(|| Arc::from(resource), |interface| Arc::from(*interface))
    })
}

#[cfg(not(feature = "wasi"))]
fn add_wasi_aliases(_signatures: &mut SignatureMap) {}

#[cfg(all(feature = "wasi", not(feature = "wasi-http")))]
fn provided_wasi_interfaces() -> Vec<&'static str> {
    crate::__engine::WASI_INTERFACES.to_vec()
}

#[cfg(feature = "wasi-http")]
fn provided_wasi_interfaces() -> Vec<&'static str> {
    crate::__engine::WASI_INTERFACES
        .iter()
        .chain(crate::__engine::WASI_HTTP_INTERFACES)
        .copied()
        .collect()
}

fn collect_resources(
    interfaces: &[(&str, ComponentExtern<'_>)],
    engine: &Engine,
) -> Vec<(ResourceType, Arc<str>, Arc<str>)> {
    interfaces
        .iter()
        .filter_map(|(interface, item)| match &item.ty {
            ComponentItem::ComponentInstance(instance) => Some(
                instance
                    .exports(engine)
                    .filter_map(|(name, item)| match item.ty {
                        ComponentItem::Resource(resource) => {
                            Some((resource, Arc::from(*interface), Arc::from(name)))
                        }
                        _ => None,
                    }),
            ),
            _ => None,
        })
        .flatten()
        .collect()
}

fn collect_functions(
    interfaces: &[(&str, ComponentExtern<'_>)],
    engine: &Engine,
    resources: &[(ResourceType, Arc<str>, Arc<str>)],
) -> Result<SignatureMap, String> {
    let mut signatures = SignatureMap::new();
    for (interface, item) in interfaces {
        let ComponentItem::ComponentInstance(instance) = &item.ty else {
            continue;
        };
        for (function, item) in instance.exports(engine) {
            let ComponentItem::ComponentFunc(ty) = item.ty else {
                continue;
            };
            let params = ty
                .params()
                .map(|(name, ty)| Ok((Arc::from(name), val_type(ty, resources)?)))
                .collect::<Result<Vec<_>, String>>()?;
            let results = ty
                .results()
                .map(|ty| val_type(ty, resources))
                .collect::<Result<Vec<_>, String>>()?;
            let result = match results.as_slice() {
                [] => None,
                [result] => Some(result.clone()),
                _ => {
                    return Err(format!(
                        "component function `{interface}.{function}` has multiple results"
                    ));
                }
            };
            let signature = Arc::new(Signature::new(
                *interface,
                function,
                ty.async_(),
                params,
                result,
            ));
            insert_signature(&mut signatures, signature);
        }
    }
    Ok(signatures)
}

fn val_type(ty: Type, resources: &[(ResourceType, Arc<str>, Arc<str>)]) -> Result<ValType, String> {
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
        Type::Float32 => ValType::F32,
        Type::Float64 => ValType::F64,
        Type::Char => ValType::Char,
        Type::String => ValType::String,
        Type::List(list) => ValType::List(Box::new(val_type(list.ty(), resources)?)),
        Type::Tuple(tuple) => ValType::Tuple(
            tuple
                .types()
                .map(|ty| val_type(ty, resources))
                .collect::<Result<_, _>>()?,
        ),
        Type::Record(record) => ValType::Record(
            record
                .fields()
                .map(|field| Ok((Arc::from(field.name), val_type(field.ty, resources)?)))
                .collect::<Result<_, String>>()?,
        ),
        Type::Variant(variant) => ValType::Variant(
            variant
                .cases()
                .map(|case| {
                    Ok((
                        Arc::from(case.name),
                        case.ty.map(|ty| val_type(ty, resources)).transpose()?,
                    ))
                })
                .collect::<Result<_, String>>()?,
        ),
        Type::Enum(enum_) => ValType::Enum(enum_.names().map(Arc::from).collect()),
        Type::Flags(flags) => ValType::Flags(flags.names().map(Arc::from).collect()),
        Type::Option(option) => ValType::Option(Box::new(val_type(option.ty(), resources)?)),
        Type::Result(result) => ValType::Result {
            ok: result
                .ok()
                .map(|ty| val_type(ty, resources).map(Box::new))
                .transpose()?,
            err: result
                .err()
                .map(|ty| val_type(ty, resources).map(Box::new))
                .transpose()?,
        },
        Type::Own(resource) => resource_type(resource, ResourceOwnership::Own, resources)?,
        Type::Borrow(resource) => resource_type(resource, ResourceOwnership::Borrow, resources)?,
        Type::Stream(stream) => ValType::Stream(
            stream
                .ty()
                .map(|ty| val_type(ty, resources).map(Box::new))
                .transpose()?,
        ),
        Type::Future(future) => ValType::Future(
            future
                .ty()
                .map(|ty| val_type(ty, resources).map(Box::new))
                .transpose()?,
        ),
        Type::Map(_) => return Err("unsupported component value type `map`".to_owned()),
        Type::ErrorContext => {
            return Err("unsupported component value type `error-context`".to_owned());
        }
        Type::FixedLengthList(_) => {
            return Err("unsupported component value type `fixed-length-list`".to_owned());
        }
    })
}

fn resource_type(
    resource: ResourceType,
    ownership: ResourceOwnership,
    resources: &[(ResourceType, Arc<str>, Arc<str>)],
) -> Result<ValType, String> {
    let (_, interface, name) = resources
        .iter()
        .find(|(candidate, _, _)| *candidate == resource)
        .ok_or_else(|| "component function uses an unnamed resource type".to_owned())?;
    Ok(ValType::Resource {
        interface: interface.clone(),
        name: name.clone(),
        ownership,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime::Config;
    use wit_component::{ComponentEncoder, StringEncoding, dummy_module, embed_component_metadata};
    use wit_parser::{ManglingAndAbi, Resolve};

    fn component_from_wit(wit: &str) -> (Engine, Component) {
        let mut resolve = Resolve::default();
        let package = resolve.push_str("signature-test.wit", wit).unwrap();
        let world = resolve.select_world(&[package], Some("test")).unwrap();
        let mut module = dummy_module(&resolve, world, ManglingAndAbi::Standard32);
        embed_component_metadata(&mut module, &resolve, world, StringEncoding::UTF8).unwrap();
        let bytes = ComponentEncoder::default()
            .module(&module)
            .unwrap()
            .validate(true)
            .encode()
            .unwrap();
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        let engine = Engine::new(&config).unwrap();
        let component = Component::new(&engine, bytes).unwrap();
        (engine, component)
    }

    #[test]
    fn reads_named_export_signature_from_component_types() {
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        let engine = Engine::new(&config).unwrap();
        let component = Component::new(
            &engine,
            include_bytes!(concat!(env!("OUT_DIR"), "/call-facts-test.wasm")),
        )
        .unwrap();
        let signatures = collect(&component, &engine).unwrap();
        let signature = signatures
            .exports
            .get("test:call-facts/agent@0.1.0")
            .and_then(|functions| functions.get("run"))
            .unwrap();

        assert_eq!(
            signature.params(),
            &[
                (Arc::from("path"), ValType::String),
                (Arc::from("authority"), ValType::String),
            ]
        );
        assert_eq!(signature.result(), Some(&ValType::String));
    }

    #[test]
    fn extracts_record_variant_result_and_resource_shapes() {
        let (engine, component) = component_from_wit(
            "package test:shapes@1.0.0;
             interface api {
               resource note;
               record entry { title: string }
               variant outcome { saved(entry), denied }
               inspect: func(note: borrow<note>, entry: entry) -> result<outcome, string>;
             }
             world test { export api; }",
        );

        let signatures = collect(&component, &engine).unwrap();
        let signature = signatures
            .exports
            .get("test:shapes/api@1.0.0")
            .and_then(|functions| functions.get("inspect"))
            .unwrap();
        let entry = ValType::Record(vec![(Arc::from("title"), ValType::String)]);
        assert_eq!(
            signature.params(),
            &[
                (
                    Arc::from("note"),
                    ValType::Resource {
                        interface: Arc::from("test:shapes/api@1.0.0"),
                        name: Arc::from("note"),
                        ownership: ResourceOwnership::Borrow,
                    },
                ),
                (Arc::from("entry"), entry.clone()),
            ]
        );
        assert_eq!(
            signature.result(),
            Some(&ValType::Result {
                ok: Some(Box::new(ValType::Variant(vec![
                    (Arc::from("saved"), Some(entry)),
                    (Arc::from("denied"), None),
                ]))),
                err: Some(Box::new(ValType::String)),
            })
        );
    }

    #[test]
    fn synthesizes_owned_wasi_resource_drops() {
        let signature = wasi_drop_signature(
            Arc::from("wasi:filesystem/types@0.2.0"),
            Arc::from("descriptor"),
        );

        assert_eq!(signature.function(), "[drop]descriptor");
        assert_eq!(signature.params()[0].0.as_ref(), "self");
        assert_eq!(
            signature.params()[0].1,
            ValType::Resource {
                interface: Arc::from("wasi:filesystem/types@0.2.0"),
                name: Arc::from("descriptor"),
                ownership: ResourceOwnership::Own,
            }
        );
        assert_eq!(signature.result(), None);
    }

    #[cfg(feature = "wasi")]
    #[test]
    fn aliases_wasi_signatures_and_nested_resource_interfaces() {
        let declared = Arc::new(Signature::new(
            "wasi:filesystem/types@0.2.0",
            "inspect",
            false,
            [(
                Arc::from("descriptors"),
                ValType::List(Box::new(ValType::Resource {
                    interface: Arc::from("wasi:filesystem/types@0.2.0"),
                    name: Arc::from("descriptor"),
                    ownership: ResourceOwnership::Borrow,
                })),
            )],
            None,
        ));
        let mut signatures = SignatureMap::new();
        insert_signature(&mut signatures, declared);

        add_wasi_aliases(&mut signatures);

        let alias = signature(&signatures, "wasi:filesystem/types@0.2.12", "inspect").unwrap();
        let ValType::List(resource) = &alias.params()[0].1 else {
            panic!("inspect did not retain its resource list")
        };
        let ValType::Resource { interface, .. } = resource.as_ref() else {
            panic!("inspect did not retain its resource")
        };
        assert_eq!(interface.as_ref(), "wasi:filesystem/types@0.2.12");
    }
}
