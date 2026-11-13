use std::sync::Arc;

use wasm_junction_core::{HeldResources, ImportDispatcher, InvocationContext, Resource, Val, Vals};
use wasmtime::AsContextMut;
use wasmtime::bail;
use wasmtime::component::types::ComponentItem;
use wasmtime::component::{
    Component, Linker, LinkerInstance, ResourceType, Type, Val as WasmtimeVal,
};

use crate::engine::{StoreData, lift_future, lift_resource, lower_future, lower_resource};
use crate::streams::{lift_stream, lower_typed_stream};
use crate::values::{LiftValue, LowerValue, from_wasmtime, to_wasmtime};

pub(crate) fn define_imports(
    linker: &mut Linker<StoreData>,
    component: &Component,
) -> Result<Vec<ResourceDefinition>, wasmtime::Error> {
    let engine = linker.engine().clone();
    let mut definitions = Vec::new();
    let mut resource_types = Vec::new();
    let mut next_runtime_type = 0_u32;
    for (interface, item) in component.component_type().imports(&engine) {
        if interface.starts_with("wasi:") {
            continue;
        }
        let ComponentItem::ComponentInstance(instance) = item.ty else {
            bail!("unsupported component import `{interface}`");
        };
        let resources = instance
            .exports(&engine)
            .filter_map(|(name, item)| match item.ty {
                ComponentItem::Resource(resource) => Some((name.to_owned(), resource)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let functions = instance
            .exports(&engine)
            .filter_map(|(name, item)| match item.ty {
                ComponentItem::ComponentFunc(function) => {
                    Some((name.to_owned(), function.async_()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut instance_linker = linker.instance(interface)?;
        for (name, resource) in resources {
            let runtime_type = if let Some((_, runtime_type)) = resource_types
                .iter()
                .find(|(candidate, _)| *candidate == resource)
            {
                *runtime_type
            } else {
                let runtime_type = next_runtime_type;
                next_runtime_type = next_runtime_type
                    .checked_add(1)
                    .ok_or_else(|| wasmtime::Error::msg("too many imported resource types"))?;
                resource_types.push((resource, runtime_type));
                definitions.push(ResourceDefinition {
                    interface: Arc::from(interface),
                    name: Arc::from(name.as_str()),
                    runtime_type,
                });
                runtime_type
            };
            let definition = definitions
                .get(runtime_type as usize)
                .cloned()
                .ok_or_else(|| wasmtime::Error::msg("missing host resource definition"))?;
            instance_linker.resource_concurrent(
                &name,
                ResourceType::host_dynamic(runtime_type),
                move |accessor, id| {
                    let definition = definition.clone();
                    Box::pin(async move {
                        let (imports, context, caller, resource) = accessor.with(|mut store| {
                            let data = store.get();
                            let released =
                                Resource::__owned(definition.interface, definition.name, id);
                            (
                                data.imports.clone(),
                                data.context.clone(),
                                data.component.clone(),
                                data.held_resources
                                    .take_owned(&released)
                                    .unwrap_or(released),
                            )
                        });
                        imports
                            .drop_resource(context, caller, resource)
                            .map_err(wasmtime::Error::new)
                    })
                },
            )?;
        }
        for (function, concurrent) in functions {
            if concurrent {
                define_concurrent(&mut instance_linker, interface, &function)?;
            } else {
                define_plain(&mut instance_linker, interface, &function)?;
            }
        }
    }
    Ok(definitions)
}

#[derive(Clone)]
pub(crate) struct ResourceDefinition {
    pub(crate) interface: Arc<str>,
    pub(crate) name: Arc<str>,
    pub(crate) runtime_type: u32,
}

fn define_concurrent(
    instance: &mut LinkerInstance<'_, StoreData>,
    interface: &str,
    function: &str,
) -> Result<(), wasmtime::Error> {
    let interface: Arc<str> = Arc::from(interface);
    let function: Arc<str> = Arc::from(function);
    instance.func_new_concurrent(&function.clone(), move |accessor, ty, params, results| {
        let interface = interface.clone();
        let function = function.clone();
        let parameter_types = ty.params().map(|(_, ty)| ty).collect::<Vec<_>>();
        let result_types = ty.results().collect::<Vec<_>>();
        Box::pin(async move {
            let args = convert_params(params, &parameter_types, &mut |value, expected| {
                from_wasmtime(value, expected, &mut |value| match value {
                    LiftValue::Resource(resource) => accessor
                        .with(|store| lift_resource(resource, store))
                        .map(Val::Resource),
                    LiftValue::Future(future) => accessor
                        .with(|mut store| lift_future(future, store.data_mut()))
                        .map(Val::Future),
                    LiftValue::Stream(stream, item_type) => accessor
                        .with(|store| lift_stream(stream, item_type, store))
                        .map(Val::Stream),
                })
            })?;
            let (imports, context, component) = accessor.with(|mut store| {
                let data = store.get();
                (
                    data.imports.clone(),
                    data.context.clone(),
                    data.component.clone(),
                )
            });
            let values = call(imports, context, component, interface, function, args).await?;
            set_results(results, values, &result_types, &mut |value, expected| {
                to_wasmtime(value, expected, &mut |value| match value {
                    LowerValue::Resource(resource, expected) => accessor
                        .with(|store| lower_resource(&resource, expected, store))
                        .map(WasmtimeVal::Resource),
                    LowerValue::Future(future) => accessor
                        .with(|mut store| lower_future(&future, store.data_mut()))
                        .map(WasmtimeVal::Future),
                    LowerValue::Stream(stream, item_type) => accessor
                        .with(|store| lower_typed_stream(stream, item_type, store))
                        .map(WasmtimeVal::Stream),
                })
            })
            .map_err(|unlowered| {
                accessor.with(|mut store| unlowered.keep_in(&mut store.get().held_resources))
            })
        })
    })
}

fn define_plain(
    instance: &mut LinkerInstance<'_, StoreData>,
    interface: &str,
    function: &str,
) -> Result<(), wasmtime::Error> {
    let interface: Arc<str> = Arc::from(interface);
    let function: Arc<str> = Arc::from(function);
    instance.func_new_async(&function.clone(), move |mut store, ty, params, results| {
        let interface = interface.clone();
        let function = function.clone();
        let parameter_types = ty.params().map(|(_, ty)| ty).collect::<Vec<_>>();
        let result_types = ty.results().collect::<Vec<_>>();
        Box::new(async move {
            let args = convert_params(params, &parameter_types, &mut |value, expected| {
                from_wasmtime(value, expected, &mut |value| match value {
                    LiftValue::Resource(resource) => {
                        lift_resource(resource, store.as_context_mut()).map(Val::Resource)
                    }
                    LiftValue::Future(future) => {
                        lift_future(future, store.data_mut()).map(Val::Future)
                    }
                    LiftValue::Stream(stream, item_type) => {
                        lift_stream(stream, item_type, store.as_context_mut()).map(Val::Stream)
                    }
                })
            })?;
            let (imports, context, component) = {
                let mut store = store.as_context_mut();
                let data = store.data_mut();
                (
                    data.imports.clone(),
                    data.context.clone(),
                    data.component.clone(),
                )
            };
            let values = call(imports, context, component, interface, function, args).await?;
            set_results(results, values, &result_types, &mut |value, expected| {
                to_wasmtime(value, expected, &mut |value| match value {
                    LowerValue::Resource(resource, expected) => {
                        lower_resource(&resource, expected, store.as_context_mut())
                            .map(WasmtimeVal::Resource)
                    }
                    LowerValue::Future(future) => {
                        lower_future(&future, store.data_mut()).map(WasmtimeVal::Future)
                    }
                    LowerValue::Stream(stream, item_type) => {
                        lower_typed_stream(stream, item_type, store.as_context_mut())
                            .map(WasmtimeVal::Stream)
                    }
                })
            })
            .map_err(|unlowered| unlowered.keep_in(&mut store.data_mut().held_resources))
        })
    })
}

fn convert_params(
    params: &[WasmtimeVal],
    parameter_types: &[Type],
    convert: &mut impl FnMut(WasmtimeVal, Option<&Type>) -> Result<Val, wasmtime::Error>,
) -> Result<Vals, wasmtime::Error> {
    params
        .iter()
        .cloned()
        .enumerate()
        .map(|(index, value)| convert(value, parameter_types.get(index)))
        .collect()
}

async fn call(
    imports: Arc<dyn ImportDispatcher>,
    context: InvocationContext,
    component: Arc<str>,
    interface: Arc<str>,
    function: Arc<str>,
    args: Vals,
) -> Result<Vals, wasmtime::Error> {
    imports
        .call(context, component, interface, function, args)
        .await
        .map_err(wasmtime::Error::new)
}

/// Lowers an import's results into the guest's result slots.
///
/// When a value fails to lower, the owned handles in the result go back with the error, so the
/// caller can keep them with the guest's and the call's cleanup drops each once.
fn set_results(
    results: &mut [WasmtimeVal],
    values: Vals,
    result_types: &[Type],
    convert: &mut impl FnMut(Val, Option<&Type>) -> Result<WasmtimeVal, wasmtime::Error>,
) -> Result<(), Unlowered> {
    let owned = Val::__owned_resources(&values);
    let unlowered = |error| Unlowered {
        error,
        owned: owned.clone(),
    };
    if results.len() != values.len() {
        return Err(unlowered(wasmtime::Error::msg(format!(
            "dispatcher returned {} values for {} result slots",
            values.len(),
            results.len()
        ))));
    }
    for (index, (result, value)) in results.iter_mut().zip(values).enumerate() {
        *result = convert(value, result_types.get(index)).map_err(unlowered)?;
    }
    Ok(())
}

/// A result that failed to lower, with the owned handles it carried.
struct Unlowered {
    error: wasmtime::Error,
    owned: Vec<Resource>,
}

impl Unlowered {
    /// Keeps the result's owned handles with the ones the guest holds, so the call's cleanup
    /// drops each once, whether or not it was lowered before the failure.
    fn keep_in(self, held: &mut HeldResources) -> wasmtime::Error {
        for resource in self.owned {
            held.insert_owned(resource);
        }
        self.error
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const FILES: &str = "example:files/host@1.0.0";

    #[test]
    fn a_result_that_fails_to_lower_midway_keeps_every_owned_handle_once() {
        let lowered = Resource::__owned(FILES, "file", 1);
        let unlowered = Resource::__owned(FILES, "file", 2);
        let held = RefCell::new(HeldResources::default());
        let mut results = vec![WasmtimeVal::Bool(false); 2];

        let error = set_results(
            &mut results,
            vec![
                Val::Resource(lowered.clone()),
                Val::Resource(unlowered.clone()),
            ],
            &[],
            &mut |value, _| match value {
                Val::Resource(file) if file.id() == 1 => {
                    held.borrow_mut().retain_lowered(file).unwrap();
                    Ok(WasmtimeVal::U32(1))
                }
                _ => Err(wasmtime::Error::msg("type mismatch: expected file")),
            },
        )
        .map_err(|unlowered| unlowered.keep_in(&mut held.borrow_mut()))
        .unwrap_err();

        assert_eq!(error.to_string(), "type mismatch: expected file");
        assert_eq!(held.borrow_mut().drain(), [lowered, unlowered]);
    }
}
