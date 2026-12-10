//! Local `Compact` derive macro compatible with `reth_codecs::Compact` plus
//! Irys's historical field bit-sizes (`u32`, `i32`, `u8`, `UnixTimestamp`,
//! `UnixTimestampMs`) and inline `u32`/`i32` encoding so we can depend on
//! upstream `reth-codecs` without maintaining a fork.

use proc_macro::TokenStream;
use proc_macro2::{Ident, TokenStream as TokenStream2};
use quote::{format_ident, quote};
use syn::{Attribute, Data, DeriveInput, Generics, LitStr, parse_macro_input};

#[derive(Debug, Clone, Eq, PartialEq)]
struct StructFieldDescriptor {
    name: String,
    ftype: String,
    is_compact: bool,
    use_alt_impl: bool,
    is_reference: bool,
    option_inner_int: Option<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
enum FieldTypes {
    StructField(StructFieldDescriptor),
    EnumVariant(String),
    EnumUnnamedField((String, bool)),
}

/// Derives `reth_codecs::Compact` with Irys's wire-compatible bitflag layout
/// and inline `u32`/`i32` (and `Option<u32>`/`Option<i32>`) support.
#[proc_macro_derive(IrysCompact, attributes(maybe_zero, reth_codecs))]
pub fn derive_irys_compact(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let DeriveInput {
        ident,
        data,
        generics,
        attrs,
        ..
    } = input;

    let has_lifetime = has_lifetime(&generics);
    let fields = get_fields(&data);

    let mut output = quote! {};
    output.extend(generate_flag_struct(&ident, &attrs, has_lifetime, &fields));
    output.extend(generate_from_to(&ident, &attrs, has_lifetime, &fields));
    output.into()
}

fn has_lifetime(generics: &Generics) -> bool {
    generics.lifetimes().next().is_some()
}

fn get_fields(data: &Data) -> Vec<FieldTypes> {
    let mut fields = vec![];

    match data {
        Data::Struct(data) => match data.fields {
            syn::Fields::Named(ref data_fields) => {
                for field in &data_fields.named {
                    load_field(field, &mut fields, false);
                }
                assert_eq!(fields.len(), data_fields.named.len(), "get_fields");
            }
            syn::Fields::Unnamed(ref data_fields) => {
                assert_eq!(
                    data_fields.unnamed.len(),
                    1,
                    "IrysCompact only allows one unnamed field. Consider making it a struct."
                );
                load_field(&data_fields.unnamed[0], &mut fields, false);
            }
            syn::Fields::Unit => unimplemented!("IrysCompact does not support unit structs"),
        },
        Data::Enum(data) => {
            for variant in &data.variants {
                fields.push(FieldTypes::EnumVariant(variant.ident.to_string()));

                match &variant.fields {
                    syn::Fields::Named(_) => {
                        panic!(
                            "Not allowed to have Enum Variants with multiple named fields. Make it a struct instead."
                        )
                    }
                    syn::Fields::Unnamed(data_fields) => {
                        assert_eq!(
                            data_fields.unnamed.len(),
                            1,
                            "IrysCompact only allows one unnamed field. Consider making it a struct."
                        );
                        load_field(&data_fields.unnamed[0], &mut fields, true);
                    }
                    syn::Fields::Unit => (),
                }
            }
        }
        Data::Union(_) => unimplemented!("IrysCompact does not support union types"),
    }

    fields
}

fn load_field(field: &syn::Field, fields: &mut Vec<FieldTypes>, is_enum: bool) {
    match field.ty {
        syn::Type::Reference(ref reference) => match &*reference.elem {
            syn::Type::Path(path) => {
                load_field_from_segments(&path.path.segments, is_enum, fields, field)
            }
            _ => unimplemented!("{:?}", &field.ident),
        },
        syn::Type::Path(ref path) => {
            load_field_from_segments(&path.path.segments, is_enum, fields, field)
        }
        _ => unimplemented!("{:?}", &field.ident),
    }
}

fn load_field_from_segments(
    segments: &syn::punctuated::Punctuated<syn::PathSegment, syn::token::PathSep>,
    is_enum: bool,
    fields: &mut Vec<FieldTypes>,
    field: &syn::Field,
) {
    if !segments.is_empty() {
        let mut ftype = String::new();
        let mut use_alt_impl = false;
        let mut option_inner_int = None;

        for (index, segment) in segments.iter().enumerate() {
            ftype.push_str(&segment.ident.to_string());
            if index < segments.len() - 1 {
                ftype.push_str("::");
            }

            use_alt_impl = should_use_alt_impl(&ftype, segment);
            if ftype == "Option" {
                option_inner_int = extract_option_inner_int(segment);
            }
        }

        if is_enum {
            fields.push(FieldTypes::EnumUnnamedField((ftype, use_alt_impl)));
        } else {
            let should_compact = is_flag_type(&ftype)
                || field.attrs.iter().any(|attr| {
                    attr.path()
                        .segments
                        .iter()
                        .any(|path| path.ident == "maybe_zero")
                });

            fields.push(FieldTypes::StructField(StructFieldDescriptor {
                name: field
                    .ident
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                ftype,
                is_compact: should_compact,
                use_alt_impl,
                is_reference: matches!(field.ty, syn::Type::Reference(_)),
                option_inner_int,
            }));
        }
    }
}

fn extract_option_inner_int(segment: &syn::PathSegment) -> Option<String> {
    if let syn::PathArguments::AngleBracketed(ref args) = segment.arguments
        && let Some(syn::GenericArgument::Type(syn::Type::Path(arg_path))) = args.args.last()
        && arg_path.path.segments.len() == 1
        && let Some(inner) = arg_path.path.segments.first()
    {
        let name = inner.ident.to_string();
        if name == "u32" || name == "i32" {
            return Some(name);
        }
    }
    None
}

fn should_use_alt_impl(ftype: &str, segment: &syn::PathSegment) -> bool {
    if (ftype == "Vec" || ftype == "Option")
        && let syn::PathArguments::AngleBracketed(ref args) = segment.arguments
        && let Some(syn::GenericArgument::Type(syn::Type::Path(arg_path))) = args.args.last()
        && let (Some(path), 1) = (arg_path.path.segments.first(), arg_path.path.segments.len())
        && [
            "B256",
            "Address",
            "Bloom",
            "TxHash",
            "BlockHash",
            "CompactPlaceholder",
        ]
        .iter()
        .any(|&s| path.ident == s)
    {
        return true;
    }
    false
}

fn get_bit_size(ftype: &str) -> u8 {
    match ftype {
        "TransactionKind" | "TxKind" | "bool" | "Option" | "Signature" => 1,
        "TxType" | "OpTxType" => 2,
        "u64" | "BlockNumber" | "TxNumber" | "ChainId" | "NumTransactions" => 4,
        "u128" => 5,
        "U256" => 6,
        // Irys extensions (wire-compatible with irys-xyz/reth-irys)
        "u32" | "i32" => 3,
        "u8" => 1,
        "UnixTimestamp" => 4,
        "UnixTimestampMs" => 5,
        _ => 0,
    }
}

fn is_flag_type(ftype: &str) -> bool {
    get_bit_size(ftype) > 0
}

fn parse_reth_codecs_path(attrs: &[Attribute]) -> syn::Result<syn::Path> {
    let mut reth_codecs_path: syn::Path = syn::parse_quote!(reth_codecs);
    for attr in attrs {
        if attr.path().is_ident("reth_codecs") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("crate") {
                    let value = meta.value()?;
                    let lit: LitStr = value.parse()?;
                    reth_codecs_path = syn::parse_str(&lit.value())?;
                    Ok(())
                } else {
                    Err(meta.error("unsupported attribute"))
                }
            })?;
        }
    }

    Ok(reth_codecs_path)
}

fn generate_flag_struct(
    ident: &Ident,
    attrs: &[Attribute],
    has_lifetime: bool,
    fields: &[FieldTypes],
) -> TokenStream2 {
    let is_enum = fields
        .iter()
        .any(|field| matches!(field, FieldTypes::EnumVariant(_)));

    let flags_ident = format_ident!("{ident}Flags");
    let mod_flags_ident = format_ident!("{ident}_flags");
    let reth_codecs = parse_reth_codecs_path(attrs).unwrap();

    let mut field_flags = vec![];

    let total_bits = if is_enum {
        field_flags.push(quote! {
            pub variant: B8,
        });
        8
    } else {
        build_struct_field_flags(
            fields
                .iter()
                .filter_map(|f| match f {
                    FieldTypes::StructField(f) => Some(f),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            &mut field_flags,
        )
    };

    if total_bits == 0 {
        return placeholder_flag_struct(ident, &flags_ident);
    }

    let (total_bytes, unused_bits) = pad_flag_struct(total_bits, &mut field_flags);

    let readable_bytes = vec![
        quote! {
            buf.get_u8(),
        };
        total_bytes
    ];

    let docs = format!(
        "Fieldset that facilitates compacting the parent type. Used bytes: {total_bytes} | Unused bits: {unused_bits}"
    );
    let bitflag_encoded_bytes = format!("Used bytes by [`{flags_ident}`]");
    let bitflag_unused_bits = format!("Unused bits for new fields by [`{flags_ident}`]");
    let impl_bitflag_encoded_bytes = if has_lifetime {
        quote! {
            impl<'a> #ident<'a> {
                #[doc = #bitflag_encoded_bytes]
                pub const fn bitflag_encoded_bytes() -> usize {
                    #total_bytes
                }
                #[doc = #bitflag_unused_bits]
                pub const fn bitflag_unused_bits() -> usize {
                    #unused_bits
                }
            }
        }
    } else {
        quote! {
            impl #ident {
                #[doc = #bitflag_encoded_bytes]
                pub const fn bitflag_encoded_bytes() -> usize {
                    #total_bytes
                }
                #[doc = #bitflag_unused_bits]
                pub const fn bitflag_unused_bits() -> usize {
                    #unused_bits
                }
            }
        }
    };

    quote! {
        #impl_bitflag_encoded_bytes
        pub use #mod_flags_ident::#flags_ident;
        #[expect(non_snake_case)]
        mod #mod_flags_ident {
            use #reth_codecs::__private::Buf;
            use #reth_codecs::__private::modular_bitfield;
            use #reth_codecs::__private::modular_bitfield::prelude::*;

            #[doc = #docs]
            #[bitfield]
            #[derive(Clone, Copy, Debug, Default)]
            pub struct #flags_ident {
                #(#field_flags)*
            }

            impl #flags_ident {
                /// Deserializes this fieldset and returns it, alongside the original slice in an advanced position.
                pub fn from(mut buf: &[u8]) -> (Self, &[u8]) {
                    (Self::from_bytes([
                        #(#readable_bytes)*
                    ]), buf)
                }
            }
        }
    }
}

fn build_struct_field_flags(
    fields: Vec<&StructFieldDescriptor>,
    field_flags: &mut Vec<TokenStream2>,
) -> usize {
    let mut total_bits: usize = 0;

    for field in fields {
        let StructFieldDescriptor {
            name,
            ftype,
            is_compact,
            ..
        } = field;
        let name = if name.is_empty() { "placeholder" } else { name };

        if *is_compact {
            if is_flag_type(ftype) {
                let name = format_ident!("{name}_len");
                let bitsize = get_bit_size(ftype);
                let bsize = format_ident!("B{bitsize}");
                total_bits += usize::from(bitsize);

                field_flags.push(quote! {
                    pub #name: #bsize ,
                });
            } else {
                let name = format_ident!("{name}");
                field_flags.push(quote! {
                    pub #name: bool ,
                });
                total_bits += 1;
            }
        }
    }

    total_bits
}

fn pad_flag_struct(total_bits: usize, field_flags: &mut Vec<TokenStream2>) -> (usize, usize) {
    let remaining = 8 - total_bits % 8;
    if remaining == 8 {
        (total_bits / 8, 0)
    } else {
        let bsize = format_ident!("B{remaining}");
        field_flags.push(quote! {
            #[skip]
            unused: #bsize ,
        });
        ((total_bits + remaining) / 8, remaining)
    }
}

fn placeholder_flag_struct(ident: &Ident, flags: &Ident) -> TokenStream2 {
    let bitflag_encoded_bytes = format!("Used bytes by [`{flags}`]");
    let bitflag_unused_bits = format!("Unused bits for new fields by [`{flags}`]");
    quote! {
        impl #ident {
            #[doc = #bitflag_encoded_bytes]
            pub const fn bitflag_encoded_bytes() -> usize {
                0
            }

            #[doc = #bitflag_unused_bits]
            pub const fn bitflag_unused_bits() -> usize {
                0
            }
        }

        /// Placeholder struct for when there is no need for a fieldset.
        #[derive(Debug, Default)]
        pub struct #flags {}

        impl #flags {
            /// Placeholder: does not read any value.
            pub fn from(mut buf: &[u8]) -> (Self, &[u8]) {
                (Self::default(), buf)
            }
            /// Placeholder: returns an empty array.
            pub fn into_bytes(self) -> [u8; 0] {
                []
            }
        }
    }
}

fn generate_from_to(
    ident: &Ident,
    attrs: &[Attribute],
    has_lifetime: bool,
    fields: &[FieldTypes],
) -> TokenStream2 {
    let flags = format_ident!("{ident}Flags");
    let reth_codecs = parse_reth_codecs_path(attrs).unwrap();

    let to_compact = generate_to_compact(fields, ident, &reth_codecs);
    let from_compact = generate_from_compact(fields, ident);

    let impl_compact = if has_lifetime {
        quote! {
            impl<'a> #reth_codecs::Compact for #ident<'a>
        }
    } else {
        quote! {
            impl #reth_codecs::Compact for #ident
        }
    };

    let has_ref_fields = fields.iter().any(|field| {
        if let FieldTypes::StructField(field) = field {
            field.is_reference
        } else {
            false
        }
    });

    let fn_from_compact = if has_ref_fields {
        quote! { unimplemented!("from_compact not supported with ref structs") }
    } else {
        quote! {
            let (flags, mut buf) = #flags::from(buf);
            #from_compact
        }
    };

    quote! {
        #impl_compact {
            fn to_compact<B>(&self, buf: &mut B) -> usize
            where
                B: #reth_codecs::__private::bytes::BufMut + AsMut<[u8]>,
            {
                let mut flags = #flags::default();
                let mut total_length = 0;
                #(#to_compact)*
                total_length
            }

            fn from_compact(mut buf: &[u8], _len: usize) -> (Self, &[u8]) {
                #fn_from_compact
            }
        }
    }
}

fn generate_to_compact(
    fields: &[FieldTypes],
    ident: &Ident,
    reth_codecs: &syn::Path,
) -> Vec<TokenStream2> {
    let mut lines = vec![quote! {
        let mut buffer = #reth_codecs::__private::bytes::BytesMut::new();
    }];

    let is_enum = fields
        .iter()
        .any(|field| matches!(field, FieldTypes::EnumVariant(_)));

    if is_enum {
        let enum_lines = generate_enum_to(fields, ident, reth_codecs);
        lines.push(quote! {
            flags.set_variant(match self {
                #(#enum_lines)*
            });
        });
    } else {
        lines.extend(generate_struct_to(fields, reth_codecs));
    }

    lines.push(quote! {
        let flags = flags.into_bytes();
        total_length += flags.len() + buffer.len();
        buf.put_slice(&flags);
        buf.put(buffer);
    });

    lines
}

fn generate_from_compact(fields: &[FieldTypes], ident: &Ident) -> TokenStream2 {
    let mut lines = vec![];
    let is_enum = fields
        .iter()
        .any(|field| matches!(field, FieldTypes::EnumVariant(_)));

    if is_enum {
        let enum_lines = generate_enum_from(fields, ident);
        lines.push(quote! {
            let obj = match flags.variant() {
                #(#enum_lines)*
                _ => unreachable!()
            };
        });
    } else {
        let (struct_lines, is_wrapper) = generate_struct_from(fields);
        lines.extend(struct_lines);

        if is_wrapper {
            lines.push(quote! {
                let obj = #ident(placeholder);
            });
        } else {
            let field_inits = fields.iter().filter_map(|field| {
                if let FieldTypes::StructField(field) = field {
                    let ident = format_ident!("{}", field.name);
                    return Some(quote! { #ident, });
                }
                None
            });

            lines.push(quote! {
                let obj = #ident {
                    #(#field_inits)*
                };
            });
        }
    }

    quote! {
        #(#lines)*
        (obj, buf)
    }
}

fn generate_struct_to(fields: &[FieldTypes], reth_codecs: &syn::Path) -> Vec<TokenStream2> {
    let mut lines = vec![];

    for field in fields {
        let FieldTypes::StructField(fd) = field else {
            unreachable!()
        };
        let StructFieldDescriptor {
            name,
            ftype,
            is_compact,
            use_alt_impl,
            option_inner_int,
            ..
        } = fd;

        let member = if name.is_empty() {
            quote! { 0 }
        } else {
            let ident = format_ident!("{name}");
            quote! { #ident }
        };

        let encode = if ftype == "u32" || ftype == "i32" {
            quote! {
                {
                    let val = self.#member;
                    let leading = usize::try_from(val.leading_zeros()).unwrap_or(0) / 8;
                    #reth_codecs::__private::bytes::BufMut::put_slice(&mut buffer, &val.to_be_bytes()[leading..]);
                    4_usize - leading
                }
            }
        } else if let Some(inner) = option_inner_int {
            let _ = inner;
            quote! {
                if let Some(val) = self.#member {
                    let leading = usize::try_from(val.leading_zeros()).unwrap_or(0) / 8;
                    let byte_len = 4_usize - leading;
                    #reth_codecs::__private::bytes::BufMut::put_u8(
                        &mut buffer,
                        u8::try_from(byte_len).unwrap_or(0),
                    );
                    #reth_codecs::__private::bytes::BufMut::put_slice(&mut buffer, &val.to_be_bytes()[leading..]);
                    1_usize
                } else {
                    0_usize
                }
            }
        } else {
            let to_compact_ident = if *use_alt_impl {
                format_ident!("specialized_to_compact")
            } else {
                format_ident!("to_compact")
            };
            quote! { #reth_codecs::Compact::#to_compact_ident(&self.#member, &mut buffer) }
        };

        if name.is_empty() {
            lines.push(quote! {
                let _len = #encode;
            });
            if is_flag_type(ftype) {
                lines.push(quote! {
                    flags.set_placeholder_len(u8::try_from(_len).unwrap_or(0));
                });
            }
            continue;
        }

        let name_ident = format_ident!("{name}");
        let set_len_method = format_ident!("set_{name}_len");
        let len_ident = format_ident!("{name}_len");

        if *is_compact && !is_flag_type(ftype) {
            let itype = format_ident!("{ftype}");
            let set_bool_method = format_ident!("set_{name}");
            lines.push(quote! {
                if self.#name_ident != #itype::zero() {
                    flags.#set_bool_method(true);
                    let _ = #encode;
                };
            });
        } else {
            lines.push(quote! {
                let #len_ident = #encode;
            });
        }

        if is_flag_type(ftype) {
            lines.push(quote! {
                flags.#set_len_method(u8::try_from(#len_ident).unwrap_or(0));
            });
        }
    }

    lines
}

fn generate_struct_from(fields: &[FieldTypes]) -> (Vec<TokenStream2>, bool) {
    let mut lines = vec![];
    let mut is_wrapper = false;

    for field in fields {
        let FieldTypes::StructField(fd) = field else {
            unreachable!()
        };
        let StructFieldDescriptor {
            name,
            ftype,
            is_compact,
            use_alt_impl,
            option_inner_int,
            ..
        } = fd;

        let (name_ident, len_ident) = if name.is_empty() {
            is_wrapper = true;
            (
                format_ident!("placeholder"),
                format_ident!("placeholder_len"),
            )
        } else {
            (format_ident!("{name}"), format_ident!("{name}_len"))
        };

        if ftype == "u32" || ftype == "i32" {
            let ident_type = format_ident!("{ftype}");
            lines.push(quote! {
                let (#name_ident, buf) = {
                    let field_len = usize::from(flags.#len_ident());
                    if field_len == 0 {
                        (0, buf)
                    } else {
                        let mut arr = [0_u8; 4];
                        arr[4 - field_len..].copy_from_slice(&buf[..field_len]);
                        (#ident_type::from_be_bytes(arr), &buf[field_len..])
                    }
                };
            });
        } else if let Some(inner) = option_inner_int {
            let inner_ident = format_ident!("{inner}");
            lines.push(quote! {
                let (#name_ident, buf) = {
                    if flags.#len_ident() == 0 {
                        (None, buf)
                    } else {
                        let inner_len = usize::from(buf[0]);
                        let buf = &buf[1..];
                        if inner_len == 0 {
                            (Some(0), buf)
                        } else {
                            let mut arr = [0_u8; 4];
                            arr[4 - inner_len..].copy_from_slice(&buf[..inner_len]);
                            (Some(#inner_ident::from_be_bytes(arr)), &buf[inner_len..])
                        }
                    }
                };
            });
        } else if ftype == "Bytes" {
            lines.push(quote! {
                let (#name_ident, buf) = Bytes::from_compact(buf, buf.len());
            });
        } else {
            let from_compact_ident = if *use_alt_impl {
                format_ident!("specialized_from_compact")
            } else {
                format_ident!("from_compact")
            };
            let ident_type = format_ident!("{ftype}");
            if !is_flag_type(ftype) && *is_compact {
                lines.push(quote! {
                    let (#name_ident, buf) = if flags.#name_ident() {
                        #ident_type::#from_compact_ident(buf, buf.len())
                    } else {
                        (#ident_type::zero(), buf)
                    };
                });
            } else if !is_flag_type(ftype) {
                lines.push(quote! {
                    let (#name_ident, buf) = #ident_type::#from_compact_ident(buf, buf.len());
                });
            } else if *is_compact {
                lines.push(quote! {
                    let (#name_ident, buf) = #ident_type::#from_compact_ident(buf, usize::from(flags.#len_ident()));
                });
            } else {
                unreachable!("flag-type fields are always compact in IrysCompact derive")
            }
        }
    }

    (lines, is_wrapper)
}

fn generate_enum_to(
    fields: &[FieldTypes],
    ident: &Ident,
    reth_codecs: &syn::Path,
) -> Vec<TokenStream2> {
    let mut lines = vec![];
    let mut iter = fields.iter().peekable();
    let mut current_variant_index: u8 = 0;

    while let Some(field) = iter.next() {
        let FieldTypes::EnumVariant(variant_name) = field else {
            unreachable!()
        };
        let variant_ident = format_ident!("{variant_name}");

        if let Some(FieldTypes::EnumUnnamedField((field_type, use_alt_impl))) = iter.peek() {
            let field_type = field_type.clone();
            let use_alt_impl = *use_alt_impl;
            iter.next();
            if field_type == "u32" || field_type == "i32" {
                lines.push(quote! {
                    #ident::#variant_ident(field) => {
                        let leading = usize::try_from(field.leading_zeros()).unwrap_or(0) / 8;
                        let byte_len = 4_usize - leading;
                        #reth_codecs::__private::bytes::BufMut::put_u8(
                            &mut buffer,
                            u8::try_from(byte_len).unwrap_or(0),
                        );
                        #reth_codecs::__private::bytes::BufMut::put_slice(
                            &mut buffer,
                            &field.to_be_bytes()[leading..],
                        );
                        #current_variant_index
                    },
                });
            } else {
                let to_compact_ident = if use_alt_impl {
                    format_ident!("specialized_to_compact")
                } else {
                    format_ident!("to_compact")
                };
                lines.push(quote! {
                    #ident::#variant_ident(field) => {
                        let _ = field.#to_compact_ident(&mut buffer);
                        #current_variant_index
                    },
                });
            }
        } else {
            lines.push(quote! {
                #ident::#variant_ident => #current_variant_index,
            });
        }
        current_variant_index += 1;
    }

    lines
}

fn generate_enum_from(fields: &[FieldTypes], ident: &Ident) -> Vec<TokenStream2> {
    let mut lines = vec![];
    let mut iter = fields.iter().peekable();
    let mut current_variant_index: u8 = 0;

    while let Some(field) = iter.next() {
        let FieldTypes::EnumVariant(variant_name) = field else {
            unreachable!()
        };
        let variant_ident = format_ident!("{variant_name}");

        if let Some(FieldTypes::EnumUnnamedField((next_ftype, use_alt_impl))) = iter.peek() {
            let next_ftype = next_ftype.clone();
            let use_alt_impl = *use_alt_impl;
            iter.next();
            if next_ftype == "u32" || next_ftype == "i32" {
                let ident_type = format_ident!("{next_ftype}");
                lines.push(quote! {
                    #current_variant_index => {
                        let inner_len = usize::from(buf[0]);
                        let buf_rest = &buf[1..];
                        let (inner, new_buf) = if inner_len == 0 {
                            (0, buf_rest)
                        } else {
                            let mut arr = [0_u8; 4];
                            arr[4 - inner_len..].copy_from_slice(&buf_rest[..inner_len]);
                            (#ident_type::from_be_bytes(arr), &buf_rest[inner_len..])
                        };
                        buf = new_buf;
                        #ident::#variant_ident(inner)
                    }
                });
            } else {
                let field_type = format_ident!("{next_ftype}");
                let from_compact_ident = if use_alt_impl {
                    format_ident!("specialized_from_compact")
                } else {
                    format_ident!("from_compact")
                };
                lines.push(quote! {
                    #current_variant_index => {
                        let (inner, new_buf) = #field_type::#from_compact_ident(buf, buf.len());
                        buf = new_buf;
                        #ident::#variant_ident(inner)
                    }
                });
            }
        } else {
            lines.push(quote! {
                #current_variant_index => #ident::#variant_ident,
            });
        }
        current_variant_index += 1;
    }

    lines
}
