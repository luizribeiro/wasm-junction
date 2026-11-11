use std::collections::BTreeMap;
use std::sync::Arc;

use wasm_junction_core::{ResourceOwnership, Signature, ValType};
use wasmtime::Engine;
use wasmtime::component::types::{ComponentExtern, ComponentItem};
use wasmtime::component::{Component, ResourceType, Type};

pub(crate) type SignatureMap = BTreeMap<(Arc<str>, Arc<str>), Arc<Signature>>;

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
    let resources = imports
        .iter()
        .chain(&exports)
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
        .collect::<Vec<_>>();
    Ok(ComponentSignatures {
        imports: collect_functions(&imports, engine, &resources)?,
        exports: collect_functions(&exports, engine, &resources)?,
    })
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
            signatures.insert((Arc::from(*interface), Arc::from(function)), signature);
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
            .get(&(Arc::from("test:call-facts/agent@0.1.0"), Arc::from("run")))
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
}
