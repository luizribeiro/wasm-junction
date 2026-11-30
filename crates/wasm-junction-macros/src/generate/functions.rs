use proc_macro2::TokenStream;
use quote::quote;
use wit_parser::{Function, Handle, Type, TypeDefKind, TypeOwner};

use super::Generator;
use super::collisions::{call_ident, parameter_ident};

impl Generator<'_> {
    pub(super) fn typed_call(
        &self,
        interface: &str,
        function: &Function,
    ) -> syn::Result<TokenStream> {
        let call = call_ident(&function.name)?;
        let function_name = &function.name;
        let fields = function
            .params
            .iter()
            .map(|param| parameter_ident(&param.name))
            .collect::<syn::Result<Vec<_>>>()?;
        let field_types = function
            .params
            .iter()
            .map(|param| self.rust_type(param.ty, function_name))
            .collect::<syn::Result<Vec<_>>>()?;
        let decoded = function
            .params
            .iter()
            .zip(&fields)
            .map(|(param, field)| self.decode(param.ty, quote!(#field.clone()), function_name))
            .collect::<syn::Result<Vec<_>>>()?;
        let encoded = function
            .params
            .iter()
            .zip(&fields)
            .map(|(param, field)| self.encode(param.ty, quote!(#field), function_name))
            .collect::<syn::Result<Vec<_>>>()?;
        let output = function
            .result
            .map_or_else(|| Ok(quote!(())), |ty| self.rust_type(ty, function_name))?;
        let signature = self.signature(interface, function)?;
        let argument_error = format!(
            "{interface}.{function_name} expected {} arguments",
            fields.len()
        );
        let (encode_output, decode_output) = if let Some(ty) = function.result {
            let encode = self.encode(ty, quote!(value), function_name)?;
            let decode = self.decode(ty, quote!(value.clone()), function_name)?;
            let error = format!("{interface}.{function_name} expected one result");
            (
                quote!(::std::vec![#encode]),
                quote! {
                    let [value] = values else {
                        return Err(::wasm_junction::TypeError::new(#error));
                    };
                    #decode
                },
            )
        } else {
            let error = format!("{interface}.{function_name} expected no results");
            (
                quote!({
                    let _ = value;
                    ::std::vec::Vec::new()
                }),
                quote! {
                    if values.is_empty() { Ok(()) } else {
                        Err(::wasm_junction::TypeError::new(#error))
                    }
                },
            )
        };
        Ok(quote! {
            #[doc = concat!("Typed view of a `", #interface, ".", #function_name, "` call.")]
            pub struct #call {
                #(#[doc = concat!("The WIT `", stringify!(#fields), "` argument.")]
                  pub #fields: #field_types,)*
            }

            #signature

            impl ::wasm_junction::TypedCall for #call {
                type Output = #output;
                const INTERFACE: &'static str = INTERFACE;
                const FUNCTION: &'static str = #function_name;

                fn from_vals(values: &[::wasm_junction::Val]) ->
                    ::std::result::Result<Self, ::wasm_junction::TypeError>
                {
                    let [#(#fields,)*] = values else {
                        return Err(::wasm_junction::TypeError::new(#argument_error));
                    };
                    Ok(Self { #(#fields: #decoded?,)* })
                }

                fn into_vals(self) -> ::wasm_junction::Vals {
                    let Self { #(#fields,)* } = self;
                    ::std::vec![#(#encoded,)*]
                }

                fn __signature() -> ::std::option::Option<&'static ::wasm_junction::Signature> {
                    static SIGNATURE: ::std::sync::OnceLock<::wasm_junction::Signature> =
                        ::std::sync::OnceLock::new();
                    ::std::option::Option::Some(SIGNATURE.get_or_init(Self::signature))
                }

                fn __encode_output(value: Self::Output) -> ::wasm_junction::Vals { #encode_output }

                fn __decode_output(values: &[::wasm_junction::Val]) ->
                    ::std::result::Result<Self::Output, ::wasm_junction::TypeError>
                { #decode_output }
            }
        })
    }

    fn signature(&self, interface: &str, function: &Function) -> syn::Result<TokenStream> {
        let call = call_ident(&function.name)?;
        let function_name = &function.name;
        let is_async = function.kind.is_async();
        let params = function
            .params
            .iter()
            .map(|param| {
                let name = &param.name;
                let ty = self.val_type(param.ty, function_name)?;
                Ok(quote!((::std::sync::Arc::from(#name), #ty)))
            })
            .collect::<syn::Result<Vec<_>>>()?;
        let result = function.result.map_or_else(
            || Ok::<TokenStream, syn::Error>(quote!(::std::option::Option::None)),
            |ty| {
                let ty = self.val_type(ty, function_name)?;
                Ok(quote!(::std::option::Option::Some(#ty)))
            },
        )?;
        Ok(quote! {
            impl #call {
                #[doc = concat!("Returns the WIT signature of `", #interface, ".", #function_name, "`.")]
                #[must_use]
                pub fn signature() -> ::wasm_junction::Signature {
                    ::wasm_junction::Signature::new(
                        INTERFACE,
                        #function_name,
                        #is_async,
                        [#(#params,)*],
                        #result,
                    )
                }
            }
        })
    }

    fn val_type(&self, ty: Type, item: &str) -> syn::Result<TokenStream> {
        Ok(match ty {
            Type::Bool => quote!(::wasm_junction::ValType::Bool),
            Type::S8 => quote!(::wasm_junction::ValType::S8),
            Type::U8 => quote!(::wasm_junction::ValType::U8),
            Type::S16 => quote!(::wasm_junction::ValType::S16),
            Type::U16 => quote!(::wasm_junction::ValType::U16),
            Type::S32 => quote!(::wasm_junction::ValType::S32),
            Type::U32 => quote!(::wasm_junction::ValType::U32),
            Type::S64 => quote!(::wasm_junction::ValType::S64),
            Type::U64 => quote!(::wasm_junction::ValType::U64),
            Type::F32 => quote!(::wasm_junction::ValType::F32),
            Type::F64 => quote!(::wasm_junction::ValType::F64),
            Type::Char => quote!(::wasm_junction::ValType::Char),
            Type::String => quote!(::wasm_junction::ValType::String),
            Type::ErrorContext => return Err(Self::unsupported(item, "error-context")),
            Type::Id(id) => self.val_type_kind(&self.resolve.types[id].kind, item)?,
        })
    }

    fn val_type_kind(&self, kind: &TypeDefKind, item: &str) -> syn::Result<TokenStream> {
        Ok(match kind {
            TypeDefKind::Type(ty) => return self.val_type(*ty, item),
            TypeDefKind::List(ty) => {
                let ty = self.val_type(*ty, item)?;
                quote!(::wasm_junction::ValType::List(::std::boxed::Box::new(#ty)))
            }
            TypeDefKind::Tuple(tuple) => {
                let types = tuple
                    .types
                    .iter()
                    .map(|ty| self.val_type(*ty, item))
                    .collect::<syn::Result<Vec<_>>>()?;
                quote!(::wasm_junction::ValType::Tuple(::std::vec![#(#types,)*]))
            }
            TypeDefKind::Record(record) => {
                let fields = record
                    .fields
                    .iter()
                    .map(|field| {
                        let name = &field.name;
                        let ty = self.val_type(field.ty, item)?;
                        Ok(quote!((::std::sync::Arc::from(#name), #ty)))
                    })
                    .collect::<syn::Result<Vec<_>>>()?;
                quote!(::wasm_junction::ValType::Record(::std::vec![#(#fields,)*]))
            }
            TypeDefKind::Variant(variant) => {
                let cases = variant
                    .cases
                    .iter()
                    .map(|case| {
                        let name = &case.name;
                        let ty = case.ty.map_or_else(
                            || Ok::<TokenStream, syn::Error>(quote!(::std::option::Option::None)),
                            |ty| {
                                let ty = self.val_type(ty, item)?;
                                Ok(quote!(::std::option::Option::Some(#ty)))
                            },
                        )?;
                        Ok(quote!((::std::sync::Arc::from(#name), #ty)))
                    })
                    .collect::<syn::Result<Vec<_>>>()?;
                quote!(::wasm_junction::ValType::Variant(::std::vec![#(#cases,)*]))
            }
            TypeDefKind::Enum(enum_) => {
                let names = enum_.cases.iter().map(|case| &case.name);
                quote!(::wasm_junction::ValType::Enum(
                    ::std::vec![#(::std::sync::Arc::from(#names),)*]
                ))
            }
            TypeDefKind::Flags(flags) => {
                let names = flags.flags.iter().map(|flag| &flag.name);
                quote!(::wasm_junction::ValType::Flags(
                    ::std::vec![#(::std::sync::Arc::from(#names),)*]
                ))
            }
            TypeDefKind::Option(ty) => {
                let ty = self.val_type(*ty, item)?;
                quote!(::wasm_junction::ValType::Option(::std::boxed::Box::new(#ty)))
            }
            TypeDefKind::Result(result) => {
                let ok = self.optional_val_type(result.ok, item)?;
                let err = self.optional_val_type(result.err, item)?;
                quote!(::wasm_junction::ValType::Result { ok: #ok, err: #err })
            }
            TypeDefKind::Handle(handle) => return self.resource_val_type(*handle, item),
            TypeDefKind::Stream(ty) => {
                let ty = self.optional_val_type(*ty, item)?;
                quote!(::wasm_junction::ValType::Stream(#ty))
            }
            TypeDefKind::Future(ty) => {
                let ty = self.optional_val_type(*ty, item)?;
                quote!(::wasm_junction::ValType::Future(#ty))
            }
            other => return Err(Self::unsupported(item, other.as_str())),
        })
    }

    fn optional_val_type(&self, ty: Option<Type>, item: &str) -> syn::Result<TokenStream> {
        ty.map_or_else(
            || Ok(quote!(::std::option::Option::None)),
            |ty| {
                let ty = self.val_type(ty, item)?;
                Ok(quote!(::std::option::Option::Some(::std::boxed::Box::new(#ty))))
            },
        )
    }

    fn resource_val_type(&self, handle: Handle, item: &str) -> syn::Result<TokenStream> {
        let (mut id, ownership) = match handle {
            Handle::Own(id) => (id, quote!(::wasm_junction::ResourceOwnership::Own)),
            Handle::Borrow(id) => (id, quote!(::wasm_junction::ResourceOwnership::Borrow)),
        };
        while let TypeDefKind::Type(Type::Id(alias)) = self.resolve.types[id].kind {
            id = alias;
        }
        let definition = &self.resolve.types[id];
        let TypeOwner::Interface(owner) = definition.owner else {
            return Err(Self::unsupported(item, "world resource"));
        };
        let interface = self
            .resolve
            .id_of(owner)
            .ok_or_else(|| Self::unsupported(item, "unnamed resource interface"))?;
        let name = definition
            .name
            .as_deref()
            .ok_or_else(|| Self::unsupported(item, "unnamed resource"))?;
        Ok(quote!(::wasm_junction::ValType::Resource {
            interface: ::std::sync::Arc::from(#interface),
            name: ::std::sync::Arc::from(#name),
            ownership: #ownership,
        }))
    }
}
