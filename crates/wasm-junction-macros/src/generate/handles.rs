use heck::ToUpperCamelCase;
use proc_macro2::{Ident, TokenStream};
use quote::quote;
use wit_parser::{Function, Handle, Type, TypeDefKind, TypeOwner};

use super::collisions::{call_ident, handle_ident, method_ident, parameter_ident};
use super::{Generator, rust_ident};

impl Generator<'_> {
    pub(super) fn handle<'a>(
        &self,
        interface: &str,
        functions: impl Iterator<Item = &'a Function>,
    ) -> syn::Result<TokenStream> {
        let handle = handle_ident(interface)?;
        let functions = functions.collect::<Vec<_>>();
        let methods = functions
            .iter()
            .map(|function| self.handle_method(function))
            .collect::<syn::Result<Vec<_>>>()?;
        let calls = functions
            .iter()
            .map(|function| call_ident(&function.name))
            .collect::<syn::Result<Vec<_>>>()?;
        Ok(quote! {
            #[doc = concat!("A typed handle for a component's `", #interface, "` export.")]
            #[derive(Clone, Debug)]
            pub struct #handle {
                handle: ::wasm_junction::__private::Handle,
            }

            impl #handle {
                /// Returns a copy whose calls carry `value` as per-call data.
                #[must_use]
                pub fn with<T: ::std::any::Any + ::std::clone::Clone + ::wasm_junction::HostBound>(
                    &self,
                    value: T,
                ) -> Self {
                    Self { handle: self.handle.with(value) }
                }

                /// Returns a copy whose calls continue the invocation in `context`.
                #[must_use]
                pub fn within(&self, context: &::wasm_junction::CallContext) -> Self {
                    Self { handle: self.handle.within(context) }
                }

                #(#methods)*
            }

            impl ::wasm_junction::InterfaceHandle for #handle {
                const INTERFACE: &'static str = INTERFACE;

                fn from_loaded(handle: ::wasm_junction::__private::Handle) -> Self {
                    Self { handle }
                }

                fn __signatures() -> ::std::vec::Vec<::wasm_junction::Signature> {
                    ::std::vec![#(call::#calls::signature(),)*]
                }
            }
        })
    }

    fn handle_method(&self, function: &Function) -> syn::Result<TokenStream> {
        let method = method_ident(&function.name)?;
        let call = call_ident(&function.name)?;
        let names = function
            .params
            .iter()
            .map(|param| parameter_ident(&param.name))
            .collect::<syn::Result<Vec<_>>>()?;
        let mut host_values = HostValueUses::default();
        let mut arguments = Vec::new();
        for (param, name) in function.params.iter().zip(&names) {
            arguments.push(match self.host_resource(param.ty, &function.name)? {
                Some(resource) => host_values.pass(&resource, name, &function.name)?,
                None => self.handle_argument(param.ty, &function.name, name)?,
            });
        }
        let (types, values): (Vec<_>, Vec<_>) = arguments.into_iter().unzip();
        let (output, convert_output) = match function.result {
            None => (quote!(()), quote!(Ok(value))),
            Some(ty) => match self.host_resource(ty, &function.name)? {
                Some(resource) => host_values.take(&resource, &function.name)?,
                None => self.handle_output(ty, &quote!(value), &function.name)?,
            },
        };
        let function_name = &function.name;
        let export = quote!(
            INTERFACE,
            <call::#call as ::wasm_junction::TypedCall>::FUNCTION,
            <call::#call as ::wasm_junction::TypedCall>::into_vals(
                call::#call { #(#names: #values,)* }
            ),
        );
        let decode = quote!(<call::#call as ::wasm_junction::TypedCall>::__decode_output(&values)
            .map_err(::wasm_junction::CallError::from));
        let (generics, docs, setup, call_export, decode) = if host_values.is_empty() {
            (
                quote!(),
                quote!(),
                quote!(),
                quote!(self.handle.call(#export)),
                decode,
            )
        } else {
            let generics = &host_values.generics;
            let preparations = &host_values.preparations;
            (
                quote!(<#(#generics: ::std::any::Any + ::wasm_junction::HostBound),*>),
                quote! {
                    ///
                    /// A resource is passed, or returned, as the host value its provider keeps
                    /// for it: the type that provider's `Host` names after the resource. Another
                    /// type fails the call with [`::wasm_junction::CallErrorKind::Refused`]. A
                    /// borrowed resource is lent as an `Arc` for the call; the guest can't keep
                    /// it.
                },
                quote! {
                    let mut __wasm_junction_values = self.handle.host_values()?;
                    #(#preparations)*
                },
                quote!(__wasm_junction_values.call(#export)),
                quote!(#decode.map_err(|error| __wasm_junction_values.release(&values, error))),
            )
        };
        Ok(quote! {
            #[doc = concat!("Calls the WIT `", #function_name, "` function.")]
            #docs
            ///
            /// # Errors
            ///
            /// Returns a [`::wasm_junction::CallError`] if the call cannot complete.
            pub async fn #method #generics (
                &self,
                #(#names: #types),*
            ) -> ::std::result::Result<#output, ::wasm_junction::CallError>
            {
                #setup
                let values = #call_export.await?;
                let value = #decode?;
                #convert_output
            }
        })
    }

    /// Returns the host resource a direct `own` or `borrow` handle of `ty` names.
    fn host_resource(&self, ty: Type, item: &str) -> syn::Result<Option<HostResource>> {
        let Type::Id(id) = ty else { return Ok(None) };
        let (target, borrowed) = match &self.resolve.types[id].kind {
            TypeDefKind::Type(ty) => return self.host_resource(*ty, item),
            TypeDefKind::Handle(Handle::Own(target)) => (*target, false),
            TypeDefKind::Handle(Handle::Borrow(target)) => (*target, true),
            _ => return Ok(None),
        };
        let resource = self
            .aliased_resource(target)
            .ok_or_else(|| Self::unsupported(item, "handle to a non-resource"))?;
        let definition = &self.resolve.types[resource];
        let name = definition
            .name
            .clone()
            .ok_or_else(|| Self::unsupported(item, "anonymous resource"))?;
        let TypeOwner::Interface(owner) = definition.owner else {
            return Err(Self::unsupported(item, "world resource"));
        };
        let owner = &self.resolve.interfaces[owner];
        let (Some(package), Some(interface)) = (owner.package, owner.name.as_deref()) else {
            return Err(Self::unsupported(item, "resource of an inline interface"));
        };
        Ok(Some(HostResource {
            interface: self.resolve.packages[package].name.interface_id(interface),
            generic: rust_ident(&name.to_upper_camel_case())?,
            name,
            borrowed,
        }))
    }

    fn handle_argument(
        &self,
        ty: Type,
        item: &str,
        value: &proc_macro2::Ident,
    ) -> syn::Result<(TokenStream, TokenStream)> {
        if let Some(mapped) =
            self.handle_stream(ty, &quote!(#value), item, StreamDirection::Output)?
        {
            return Ok(mapped);
        }
        let owned = self.rust_type(ty, item)?;
        match self.argument_kind(ty) {
            ArgumentKind::Value => Ok((owned, quote!(#value))),
            ArgumentKind::String => Ok((quote!(&str), quote!(#value.to_owned()))),
            ArgumentKind::List(element) => {
                let element = self.rust_type(element, item)?;
                Ok((quote!(&[#element]), quote!(#value.to_vec())))
            }
            ArgumentKind::StringList => Ok((
                quote!(&[impl ::std::convert::AsRef<str>]),
                quote!(#value.iter().map(|value| value.as_ref().to_owned()).collect()),
            )),
            ArgumentKind::Option(element) => {
                let element_type = self.rust_type(element, item)?;
                match self.argument_kind(element) {
                    ArgumentKind::String => Ok((
                        quote!(::std::option::Option<&str>),
                        quote!(#value.map(str::to_owned)),
                    )),
                    ArgumentKind::Value => {
                        Ok((quote!(::std::option::Option<#element_type>), quote!(#value)))
                    }
                    _ => Ok((
                        quote!(::std::option::Option<&#element_type>),
                        quote!(#value.cloned()),
                    )),
                }
            }
            ArgumentKind::Borrowed => Ok((quote!(&#owned), quote!(#value.clone()))),
        }
    }

    fn handle_output(
        &self,
        ty: Type,
        value: &TokenStream,
        item: &str,
    ) -> syn::Result<(TokenStream, TokenStream)> {
        self.handle_stream(ty, value, item, StreamDirection::Input)?
            .map_or_else(|| Ok((self.rust_type(ty, item)?, quote!(Ok(value)))), Ok)
    }

    fn handle_stream(
        &self,
        ty: Type,
        value: &TokenStream,
        item: &str,
        direction: StreamDirection,
    ) -> syn::Result<Option<(TokenStream, TokenStream)>> {
        if let Some(payload_type) = self.stream_item(ty) {
            let payload = self.rust_type(payload_type, item)?;
            return Ok(Some((
                direction.ty(&payload),
                self.convert_stream(direction, value, payload_type, item)?,
            )));
        }
        let Type::Id(id) = ty else { return Ok(None) };
        match &self.resolve.types[id].kind {
            TypeDefKind::Option(payload) if self.direct_stream(*payload) => {
                let payload_type = self
                    .stream_item(*payload)
                    .ok_or_else(|| Self::unsupported(item, "stream"))?;
                let payload = self.rust_type(payload_type, item)?;
                let ty = direction.ty(&payload);
                let converted =
                    self.convert_stream(direction, &quote!(value), payload_type, item)?;
                let mapped = match direction {
                    StreamDirection::Output => quote!(#value.map(|value| #converted)),
                    StreamDirection::Input => quote!(#value
                        .map(|value| #converted)
                        .transpose()
                        .map_err(|error|
                            ::wasm_junction::CallError::trap(error.to_string()))),
                };
                Ok(Some((quote!(::std::option::Option<#ty>), mapped)))
            }
            TypeDefKind::Result(result)
                if result.ok.is_some_and(|ty| self.direct_stream(ty))
                    || result.err.is_some_and(|ty| self.direct_stream(ty)) =>
            {
                let (ok_ty, ok) = self.handle_result_side(result.ok, true, item, direction)?;
                let (err_ty, err) = self.handle_result_side(result.err, false, item, direction)?;
                Ok(Some((
                    quote!(::std::result::Result<#ok_ty, #err_ty>),
                    quote!(match #value { #ok, #err }),
                )))
            }
            _ => Ok(None),
        }
    }

    fn handle_result_side(
        &self,
        ty: Option<Type>,
        ok: bool,
        item: &str,
        direction: StreamDirection,
    ) -> syn::Result<(TokenStream, TokenStream)> {
        let constructor = if ok { quote!(Ok) } else { quote!(Err) };
        let Some(ty) = ty else {
            return Ok((quote!(()), quote!(#constructor(()) => #constructor(()))));
        };
        if self.direct_stream(ty) {
            let payload_type = self
                .stream_item(ty)
                .ok_or_else(|| Self::unsupported(item, "stream"))?;
            let payload = self.rust_type(payload_type, item)?;
            let mapped = self.convert_stream(direction, &quote!(value), payload_type, item)?;
            let arm = match direction {
                StreamDirection::Output => {
                    quote!(#constructor(value) => #constructor(#mapped))
                }
                StreamDirection::Input => {
                    quote!(#constructor(value) => #mapped.map(#constructor))
                }
            };
            Ok((direction.ty(&payload), arm))
        } else {
            Ok((
                self.rust_type(ty, item)?,
                quote!(#constructor(value) => #constructor(value)),
            ))
        }
    }

    fn convert_stream(
        &self,
        direction: StreamDirection,
        value: &TokenStream,
        payload: Type,
        item: &str,
    ) -> syn::Result<TokenStream> {
        match direction {
            StreamDirection::Output => {
                let encoded = self.encode(payload, quote!(item), item)?;
                Ok(quote!(#value.__into_handle_with(move |item| {
                    Ok::<_, ::wasm_junction::CallError>(#encoded)
                })))
            }
            StreamDirection::Input => {
                let decoded = self.decode(payload, quote!(item), item)?;
                let payload = self.rust_type(payload, item)?;
                Ok(quote!(::wasm_junction::InputStream::__from_handle_with(
                    #value,
                    move |item| {
                        let decoded: ::std::result::Result<
                            #payload,
                            ::wasm_junction::TypeError,
                        > = #decoded;
                        decoded.map_err(|error|
                            ::wasm_junction::CallError::trap(error.to_string()))
                    },
                ).map_err(|error|
                    ::wasm_junction::CallError::trap(error.to_string()))))
            }
        }
    }

    fn argument_kind(&self, ty: Type) -> ArgumentKind {
        let Type::Id(id) = ty else {
            return if ty == Type::String {
                ArgumentKind::String
            } else {
                ArgumentKind::Value
            };
        };
        match &self.resolve.types[id].kind {
            TypeDefKind::Type(target) => self.argument_kind(*target),
            TypeDefKind::List(element)
                if matches!(self.argument_kind(*element), ArgumentKind::String) =>
            {
                ArgumentKind::StringList
            }
            TypeDefKind::List(element) => ArgumentKind::List(*element),
            TypeDefKind::Option(element) => ArgumentKind::Option(*element),
            TypeDefKind::Enum(_) | TypeDefKind::Flags(_) => ArgumentKind::Value,
            _ => ArgumentKind::Borrowed,
        }
    }
}

/// A resource that a host provider defines and a handle passes host values of.
struct HostResource {
    interface: String,
    name: String,
    generic: Ident,
    borrowed: bool,
}

/// The host values a handle method passes and takes back: one type parameter per resource, and
/// the statements that file each argument.
#[derive(Default)]
struct HostValueUses {
    generics: Vec<Ident>,
    resources: Vec<(String, String)>,
    preparations: Vec<TokenStream>,
}

impl HostValueUses {
    fn is_empty(&self) -> bool {
        self.generics.is_empty()
    }

    /// Gives the host value in argument `name` to the guest, or lends it when it is borrowed.
    fn pass(
        &mut self,
        resource: &HostResource,
        name: &Ident,
        item: &str,
    ) -> syn::Result<(TokenStream, TokenStream)> {
        let generic = self.generic(resource, item)?;
        let (ty, file) = if resource.borrowed {
            (quote!(&::std::sync::Arc<#generic>), quote!(lend))
        } else {
            (quote!(#generic), quote!(give))
        };
        let (interface, resource) = (&resource.interface, &resource.name);
        self.preparations.push(quote! {
            let #name = __wasm_junction_values.#file::<#generic>(#interface, #resource, #name)?;
        });
        Ok((ty, quote!(#name)))
    }

    /// Takes the host value the guest returned out of its provider's table.
    fn take(
        &mut self,
        resource: &HostResource,
        item: &str,
    ) -> syn::Result<(TokenStream, TokenStream)> {
        let generic = self.generic(resource, item)?;
        Ok((
            quote!(#generic),
            quote!(__wasm_junction_values.take::<#generic>(value)),
        ))
    }

    /// Returns the type parameter for `resource`'s values, refusing a second resource that
    /// would take the same name.
    fn generic(&mut self, resource: &HostResource, item: &str) -> syn::Result<Ident> {
        let key = (resource.interface.clone(), resource.name.clone());
        match self
            .generics
            .iter()
            .position(|generic| *generic == resource.generic)
        {
            Some(index) if self.resources[index] == key => Ok(resource.generic.clone()),
            Some(_) => Err(Generator::unsupported(item, "two resources with one name")),
            None => {
                self.generics.push(resource.generic.clone());
                self.resources.push(key);
                Ok(resource.generic.clone())
            }
        }
    }
}

enum ArgumentKind {
    Value,
    String,
    List(Type),
    StringList,
    Option(Type),
    Borrowed,
}

#[derive(Clone, Copy)]
enum StreamDirection {
    Input,
    Output,
}

impl StreamDirection {
    fn ty(self, payload: &TokenStream) -> TokenStream {
        match self {
            Self::Output => quote!(::wasm_junction::OutputStream<#payload>),
            Self::Input => quote!(::wasm_junction::InputStream<#payload>),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    use wit_parser::{Resolve, Type, WorldItem};

    use super::{Generator, HostResource, HostValueUses};

    fn generator(resolve: &Resolve) -> Generator<'_> {
        Generator {
            resolve,
            errors: HashSet::default(),
            selected: HashMap::default(),
            with: HashMap::default(),
            in_call_module: false,
        }
    }

    fn parse(wit: &str) -> Resolve {
        let mut resolve = Resolve::default();
        resolve.push_str("test.wit", wit).unwrap();
        resolve
    }

    fn interface_params(resolve: &Resolve, interface: &str, function: &str) -> Vec<Type> {
        let (_, interface) = resolve
            .interfaces
            .iter()
            .find(|(_, candidate)| candidate.name.as_deref() == Some(interface))
            .unwrap();
        let function = &interface.functions[function];
        function.params.iter().map(|param| param.ty).collect()
    }

    fn resolved(resolve: &Resolve, ty: Type) -> HostResource {
        generator(resolve)
            .host_resource(ty, "item")
            .unwrap()
            .unwrap()
    }

    #[test]
    fn handles_name_the_resource_and_interface_that_define_it() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/foreign-resource");
        let mut resolve = Resolve::default();
        resolve.push_path(path).unwrap();
        let [borrowed] = interface_params(&resolve, "hooks", "review")[..] else {
            panic!("review takes one call")
        };
        let [owned] = interface_params(&resolve, "hooks", "keep")[..] else {
            panic!("keep takes one call")
        };

        for (ty, borrows) in [(borrowed, true), (owned, false)] {
            let resource = resolved(&resolve, ty);
            assert_eq!(resource.interface, "test:hooks/tools");
            assert_eq!(resource.name, "paused-call");
            assert_eq!(resource.generic, "PausedCall");
            assert_eq!(resource.borrowed, borrows);
        }
        assert!(
            generator(&resolve)
                .host_resource(Type::String, "item")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn two_resources_with_one_name_cannot_share_a_method() {
        let resolve = parse(
            "package test:clash;
             interface left { resource session; }
             interface right { resource session; }
             interface both {
               use left.{session};
               use right.{session as other};
               pair: func(first: session, second: other);
             }",
        );
        let [first, second] = interface_params(&resolve, "both", "pair")[..] else {
            panic!("pair takes two sessions")
        };
        let mut uses = HostValueUses::default();

        let generic = uses.generic(&resolved(&resolve, first), "pair").unwrap();
        let error = uses
            .generic(&resolved(&resolve, second), "pair")
            .unwrap_err();

        assert_eq!(generic, "Session");
        assert_eq!(
            uses.generic(&resolved(&resolve, first), "pair").unwrap(),
            generic
        );
        assert!(
            error.to_string().contains("two resources with one name"),
            "{error}"
        );
    }

    #[test]
    fn world_and_inline_interface_resources_are_unsupported() {
        let resolve = parse(
            "package test:worlds;
             world plugin {
               resource ticket;
               import tools: interface { resource pass; open: func() -> pass; }
               import check: func(value: ticket);
             }",
        );
        let world = resolve.worlds.iter().next().unwrap().1;
        let function = |name: &str| {
            world
                .imports
                .values()
                .find_map(|item| match item {
                    WorldItem::Function(function) if function.name == name => {
                        Some(function.clone())
                    }
                    _ => None,
                })
                .unwrap()
        };
        let ticket = function("check").params[0].ty;
        let pass = resolve
            .interfaces
            .iter()
            .find_map(|(_, interface)| interface.functions.get("open"))
            .and_then(|open| open.result)
            .unwrap();

        for (ty, reason) in [
            (ticket, "world resource"),
            (pass, "resource of an inline interface"),
        ] {
            let error = generator(&resolve)
                .host_resource(ty, "item")
                .map(|_| ())
                .unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
        }
    }
}
