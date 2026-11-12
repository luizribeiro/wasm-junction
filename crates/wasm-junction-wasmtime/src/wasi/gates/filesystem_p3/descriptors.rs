use wasmtime::AsContextMut;
use wasmtime::component::{Accessor, Linker, Resource};
use wasmtime_wasi::filesystem::{WasiFilesystem, WasiFilesystemView};
use wasmtime_wasi::p3::bindings::filesystem::types::{
    Advice, DescriptorFlags, DescriptorStat, DescriptorType, ErrorCode, HostDescriptorWithStore,
    MetadataHashValue, NewTimestamp, OpenFlags, PathFlags,
};
use wasmtime_wasi::p3::filesystem::FilesystemResult;

use super::{
    CallError, DESCRIPTOR, Descriptor, INTERFACE, RealConcurrent, Val, Vals, convert_trappable,
    finish, finish_p3_error, into_val, resource_from_val, resource_to_val, result_payload,
    scope_values, shape, trampoline, try_from_val,
};
use crate::engine::StoreData;
use crate::wasi::gates::codec::value_codec;
use crate::wasi::gates::filesystem::gate::{
    add_context_for, join_guest_path, validate_context_for,
};

fn add_context(
    args: &[Val],
    positions: &[usize],
    store: &mut StoreData,
) -> Result<wasm_junction_core::EngineFacts, CallError> {
    add_context_for(INTERFACE, args, positions, store)
}

fn validate_context(
    args: &[Val],
    positions: &[usize],
    store: &mut StoreData,
) -> Result<(), CallError> {
    validate_context_for(INTERFACE, args, positions, store)
}

value_codec!(P3Val, into_p3_val, try_from_p3_val);

macro_rules! p3_via_wasi {
    ($($ty:ty),+ $(,)?) => {$(
        impl From<$ty> for P3Val {
            fn from(value: $ty) -> Self {
                Self(into_val(value))
            }
        }

        impl TryFrom<P3Val> for $ty {
            type Error = CallError;

            fn try_from(value: P3Val) -> Result<Self, Self::Error> {
                try_from_val(value.0)
            }
        }
    )+};
}

p3_via_wasi!(
    (),
    u64,
    String,
    Advice,
    DescriptorFlags,
    DescriptorStat,
    DescriptorType,
    ErrorCode,
    MetadataHashValue,
    NewTimestamp,
    OpenFlags,
    PathFlags,
);

impl From<Resource<Descriptor>> for P3Val {
    fn from(value: Resource<Descriptor>) -> Self {
        Self(resource_to_val(&value, INTERFACE, DESCRIPTOR))
    }
}

impl TryFrom<P3Val> for Resource<Descriptor> {
    type Error = CallError;

    fn try_from(value: P3Val) -> Result<Self, Self::Error> {
        resource_from_val(value.0, INTERFACE, DESCRIPTOR)
    }
}

fn result_value<T>(result: Result<T, ErrorCode>) -> Val
where
    P3Val: From<T>,
    T: 'static,
{
    Val::Result(match result {
        Ok(value) => Ok(result_payload::<T>(into_p3_val(value))),
        Err(error) => Err(Some(Box::new(into_p3_val::<ErrorCode>(error)))),
    })
}

fn decode_result<T>(values: Vals) -> Result<Result<T, ErrorCode>, CallError>
where
    T: TryFrom<P3Val, Error = CallError>,
{
    let [Val::Result(result)] = <[Val; 1]>::try_from(values).map_err(|_| shape("result"))? else {
        return Err(shape("result"));
    };
    match result {
        Ok(value) => {
            try_from_p3_val(value.map_or_else(|| Val::Tuple(Vec::new()), |value| *value)).map(Ok)
        }
        Err(value) => {
            try_from_p3_val(value.map_or_else(|| Val::Tuple(Vec::new()), |value| *value)).map(Err)
        }
    }
}

macro_rules! gate_descriptor {
    ($linker:ident, $name:literal, $method:path, [$($position:expr),+],
     ($($arg:ident: $ty:ty),*) -> $ok:ty) => {
        $linker.instance(INTERFACE)?.func_wrap_concurrent(
            $name,
            |accessor, ($($arg,)*): ($($ty,)*)| Box::pin(async move {
                let invocation = accessor.with(|mut access| access.get().context.invocation_id())
                    .ok_or_else(|| wasmtime::Error::msg("WASI call has no invocation id"))?;
                let args = scope_values(vec![$(into_p3_val($arg)),*], invocation);
                let facts = accessor.with(
                    |mut access| add_context(&args, &[$($position),+], access.get()),
                )
                    .map_err(wasmtime::Error::new)?;
                let real: RealConcurrent = |accessor, args| Box::pin(async move {
                    accessor.with(|mut access| validate_context(
                        &args, &[$($position),+], access.get(),
                    ))?;
                    let mut args = args.into_iter();
                    $(let $arg = try_from_p3_val::<$ty>(args.next()
                        .ok_or_else(|| shape("another argument"))?)?;)*
                    let view = accessor.with_getter::<WasiFilesystem>(WasiFilesystemView::filesystem);
                    let result = $method(&view $(, $arg)*).await;
                    Ok(vec![result_value(convert_trappable(result)?)])
                });
                let outcome = trampoline::gate_concurrent_with_facts(
                    accessor, INTERFACE, $name, args, facts, real,
                ).await;
                Ok((finish_p3_error(
                    outcome, ErrorCode::Access, decode_result::<$ok>,
                )?,))
            }),
        )?;
    };
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn open_at(
    accessor: &Accessor<StoreData, WasiFilesystem>,
    descriptor: Resource<Descriptor>,
    path_flags: PathFlags,
    path: String,
    open_flags: OpenFlags,
    flags: DescriptorFlags,
) -> FilesystemResult<Resource<Descriptor>> {
    let parent_path = accessor
        .with(|mut access| {
            access
                .as_context_mut()
                .data()
                .descriptor_guest_path(descriptor.rep())
                .map(str::to_owned)
        })
        .ok_or(ErrorCode::Access)?;
    let guest_path = join_guest_path(&parent_path, &path).ok_or(ErrorCode::Access)?;
    let opened =
        HostDescriptorWithStore::open_at(accessor, descriptor, path_flags, path, open_flags, flags)
            .await?;
    accessor.with(|mut access| {
        access
            .as_context_mut()
            .data_mut()
            .set_descriptor_guest_path(opened.rep(), guest_path);
    });
    Ok(opened)
}

pub(super) fn add_metadata(linker: &mut Linker<StoreData>) -> wasmtime::Result<()> {
    gate_descriptor!(linker, "[method]descriptor.advise", HostDescriptorWithStore::advise, [0],
        (descriptor: Resource<Descriptor>, offset: u64, length: u64, advice: Advice) -> ());
    gate_descriptor!(linker, "[method]descriptor.sync-data", HostDescriptorWithStore::sync_data,
        [0], (descriptor: Resource<Descriptor>) -> ());
    gate_descriptor!(linker, "[method]descriptor.get-flags", HostDescriptorWithStore::get_flags,
        [0], (descriptor: Resource<Descriptor>) -> DescriptorFlags);
    gate_descriptor!(linker, "[method]descriptor.get-type", HostDescriptorWithStore::get_type,
        [0], (descriptor: Resource<Descriptor>) -> DescriptorType);
    gate_descriptor!(linker, "[method]descriptor.set-size", HostDescriptorWithStore::set_size,
        [0], (descriptor: Resource<Descriptor>, size: u64) -> ());
    gate_descriptor!(linker, "[method]descriptor.set-times", HostDescriptorWithStore::set_times,
        [0], (descriptor: Resource<Descriptor>, accessed: NewTimestamp,
            modified: NewTimestamp) -> ());
    gate_descriptor!(linker, "[method]descriptor.stat", HostDescriptorWithStore::stat,
        [0], (descriptor: Resource<Descriptor>) -> DescriptorStat);
    gate_descriptor!(linker, "[method]descriptor.sync", HostDescriptorWithStore::sync,
        [0], (descriptor: Resource<Descriptor>) -> ());
    gate_descriptor!(linker, "[method]descriptor.metadata-hash",
        HostDescriptorWithStore::metadata_hash, [0],
        (descriptor: Resource<Descriptor>) -> MetadataHashValue);
    gate_descriptor!(linker, "[method]descriptor.metadata-hash-at",
        HostDescriptorWithStore::metadata_hash_at, [0],
        (descriptor: Resource<Descriptor>, path_flags: PathFlags,
            path: String) -> MetadataHashValue);
    Ok(())
}

pub(super) fn add_paths(linker: &mut Linker<StoreData>) -> wasmtime::Result<()> {
    gate_descriptor!(linker, "[method]descriptor.open-at", open_at, [0],
        (descriptor: Resource<Descriptor>, path_flags: PathFlags, path: String,
            open_flags: OpenFlags, flags: DescriptorFlags) -> Resource<Descriptor>);
    gate_descriptor!(linker, "[method]descriptor.create-directory-at",
        HostDescriptorWithStore::create_directory_at, [0],
        (descriptor: Resource<Descriptor>, path: String) -> ());
    gate_descriptor!(linker, "[method]descriptor.stat-at", HostDescriptorWithStore::stat_at, [0],
        (descriptor: Resource<Descriptor>, path_flags: PathFlags,
            path: String) -> DescriptorStat);
    gate_descriptor!(linker, "[method]descriptor.set-times-at",
        HostDescriptorWithStore::set_times_at, [0],
        (descriptor: Resource<Descriptor>, path_flags: PathFlags, path: String,
            accessed: NewTimestamp, modified: NewTimestamp) -> ());
    gate_descriptor!(linker, "[method]descriptor.link-at", HostDescriptorWithStore::link_at,
        [0, 3], (descriptor: Resource<Descriptor>, old_path_flags: PathFlags,
            old_path: String, new_descriptor: Resource<Descriptor>, new_path: String) -> ());
    gate_descriptor!(linker, "[method]descriptor.readlink-at",
        HostDescriptorWithStore::readlink_at, [0],
        (descriptor: Resource<Descriptor>, path: String) -> String);
    gate_descriptor!(linker, "[method]descriptor.remove-directory-at",
        HostDescriptorWithStore::remove_directory_at, [0],
        (descriptor: Resource<Descriptor>, path: String) -> ());
    gate_descriptor!(linker, "[method]descriptor.rename-at", HostDescriptorWithStore::rename_at,
        [0, 2], (descriptor: Resource<Descriptor>, old_path: String,
            new_descriptor: Resource<Descriptor>, new_path: String) -> ());
    gate_descriptor!(linker, "[method]descriptor.symlink-at", HostDescriptorWithStore::symlink_at,
        [0], (descriptor: Resource<Descriptor>, old_path: String, new_path: String) -> ());
    gate_descriptor!(linker, "[method]descriptor.unlink-file-at",
        HostDescriptorWithStore::unlink_file_at, [0],
        (descriptor: Resource<Descriptor>, path: String) -> ());
    Ok(())
}

pub(super) fn add_identity(linker: &mut Linker<StoreData>) -> wasmtime::Result<()> {
    const NAME: &str = "[method]descriptor.is-same-object";
    linker.instance(INTERFACE)?.func_wrap_concurrent(
        NAME,
        |accessor, (descriptor, other): (Resource<Descriptor>, Resource<Descriptor>)| {
            Box::pin(async move {
                let invocation = accessor
                    .with(|mut access| access.get().context.invocation_id())
                    .ok_or_else(|| wasmtime::Error::msg("WASI call has no invocation id"))?;
                let args = scope_values(
                    vec![into_p3_val(descriptor), into_p3_val(other)],
                    invocation,
                );
                let facts = accessor
                    .with(|mut access| add_context(&args, &[0, 1], access.get()))
                    .map_err(wasmtime::Error::new)?;
                let real: RealConcurrent = |accessor, args| {
                    Box::pin(async move {
                        accessor
                            .with(|mut access| validate_context(&args, &[0, 1], access.get()))?;
                        let mut args = args.into_iter();
                        let descriptor = try_from_p3_val::<Resource<Descriptor>>(
                            args.next().ok_or_else(|| shape(DESCRIPTOR))?,
                        )?;
                        let other = try_from_p3_val::<Resource<Descriptor>>(
                            args.next().ok_or_else(|| shape(DESCRIPTOR))?,
                        )?;
                        let view =
                            accessor.with_getter::<WasiFilesystem>(WasiFilesystemView::filesystem);
                        let same =
                            HostDescriptorWithStore::is_same_object(&view, descriptor, other)
                                .await
                                .map_err(|error| CallError::trap(error.to_string()))?;
                        Ok(vec![into_val(same)])
                    })
                };
                let outcome = trampoline::gate_concurrent_with_facts(
                    accessor, INTERFACE, NAME, args, facts, real,
                )
                .await;
                Ok((finish::<bool>(outcome)?,))
            })
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use wasm_junction_core::{CallErrorKind, InvocationId, Resource as JunctionResource};
    use wasmtime::component::Resource;
    use wasmtime_wasi::FsPerms;

    use super::*;
    use crate::wasi::gates::filesystem_p3::test_support::{
        TestDirectory, TestDispatcher, preopens, store,
    };

    #[tokio::test(flavor = "current_thread")]
    async fn open_records_its_guest_path_and_rename_carries_both_paths() {
        let first = TestDirectory::new("p3-first-root");
        let second = TestDirectory::new("p3-second-root");
        std::fs::write(first.path().join("note.txt"), b"note").unwrap();
        let mut store = store(
            &[
                (first.path(), "/first", FsPerms::ReadWrite),
                (second.path(), "/second", FsPerms::ReadWrite),
            ],
            TestDispatcher::passing(),
        );

        store
            .run_concurrent(async |accessor| -> wasmtime::Result<()> {
                let roots = preopens(accessor);
                let first_root = roots.iter().find(|(_, path)| path == "/first").unwrap().0;
                let second_root = roots.iter().find(|(_, path)| path == "/second").unwrap().0;
                let filesystem =
                    accessor.with_getter::<WasiFilesystem>(WasiFilesystemView::filesystem);
                let opened = open_at(
                    &filesystem,
                    Resource::new_borrow(first_root),
                    PathFlags::empty(),
                    "note.txt".to_owned(),
                    OpenFlags::empty(),
                    DescriptorFlags::READ,
                )
                .await
                .unwrap();
                accessor.with(|mut access| {
                    assert_eq!(
                        access.get().descriptor_guest_path(opened.rep()),
                        Some("/first/note.txt")
                    );
                    let invocation = access.get().context.invocation_id().unwrap();
                    let mut args = scope_values(
                        vec![
                            resource_to_val(
                                &Resource::<Descriptor>::new_borrow(first_root),
                                INTERFACE,
                                DESCRIPTOR,
                            ),
                            Val::String("note.txt".to_owned()),
                            resource_to_val(
                                &Resource::<Descriptor>::new_borrow(second_root),
                                INTERFACE,
                                DESCRIPTOR,
                            ),
                            Val::String("renamed.txt".to_owned()),
                        ],
                        invocation,
                    );
                    let facts = add_context(&args, &[0, 2], access.get()).unwrap();
                    crate::wasi::gates::apply_fact_context(&mut args, &facts);
                    assert!(matches!(args.get(4), Some(Val::String(root)) if root == "/first"));
                    assert!(matches!(args.get(5), Some(Val::String(root)) if root == "/second"));
                });
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn p3_gates_refuse_wrong_or_missing_descriptor_provenance() {
        let directory = TestDirectory::new("p3-provenance");
        let mut store = store(
            &[(directory.path(), "/data", FsPerms::ReadWrite)],
            TestDispatcher::passing(),
        );

        store
            .run_concurrent(async |accessor| -> wasmtime::Result<()> {
                let descriptor = preopens(accessor)[0].0;
                accessor.with(|mut access| {
                    let invocation = access.get().context.invocation_id().unwrap();
                    let invalid = [
                        JunctionResource::__borrowed_for_invocation(
                            "wasi:filesystem/types@0.2.12",
                            DESCRIPTOR,
                            descriptor,
                            invocation,
                        ),
                        JunctionResource::__borrowed_for_invocation(
                            INTERFACE,
                            DESCRIPTOR,
                            descriptor,
                            InvocationId::__from_counter(2),
                        ),
                        JunctionResource::__borrowed(INTERFACE, DESCRIPTOR, descriptor),
                    ];
                    for resource in invalid {
                        let error = validate_context(
                            &[Val::Resource(resource), Val::String("/data".to_owned())],
                            &[0],
                            access.get(),
                        )
                        .unwrap_err();
                        assert_eq!(error.kind(), CallErrorKind::Refused);
                    }
                    access.get().remove_descriptor_guest_path(descriptor);
                    let resource = JunctionResource::__borrowed_for_invocation(
                        INTERFACE, DESCRIPTOR, descriptor, invocation,
                    );
                    let error = validate_context(
                        &[Val::Resource(resource), Val::String("/data".to_owned())],
                        &[0],
                        access.get(),
                    )
                    .unwrap_err();
                    assert_eq!(error.kind(), CallErrorKind::Refused);
                });
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
    }
}
