use std::any::{Any, TypeId};
use std::collections::VecDeque;
use std::error::Error;
use std::fmt::{self, Debug, Display};
use std::future::poll_fn;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};

use crate::{CallError, CompiledComponent, HostBound, TypeError, Val};

static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(1);

struct StreamState {
    chunks: VecDeque<StreamChunk>,
    end: StreamEnd,
    reader_taken: bool,
    reader_waker: Option<Waker>,
    writers: usize,
}

enum StreamChunk {
    Bytes(Vec<u8>),
    Values(Vec<Val>),
    Items(ErasedItems),
}

#[cfg(not(target_arch = "wasm32"))]
type ErasedItems = Box<dyn Any + Send + Sync>;
#[cfg(target_arch = "wasm32")]
type ErasedItems = Box<dyn Any>;
#[cfg(not(target_arch = "wasm32"))]
type ItemEncoder = Arc<dyn Fn(ErasedItems) -> Result<Vec<Val>, StreamError> + Send + Sync>;
#[cfg(target_arch = "wasm32")]
type ItemEncoder = Arc<dyn Fn(ErasedItems) -> Result<Vec<Val>, StreamError>>;
#[cfg(not(target_arch = "wasm32"))]
type ItemDecoder<T> = Arc<dyn Fn(Val) -> Result<T, StreamError> + Send + Sync>;
#[cfg(target_arch = "wasm32")]
type ItemDecoder<T> = Arc<dyn Fn(Val) -> Result<T, StreamError>>;

#[cfg(not(target_arch = "wasm32"))]
type ItemMap = Arc<dyn Fn(Val) -> Val + Send + Sync>;
#[cfg(target_arch = "wasm32")]
type ItemMap = Arc<dyn Fn(Val) -> Val>;
#[cfg(not(target_arch = "wasm32"))]
type ItemCheck = Arc<dyn Fn(Val) -> Result<Val, CallError> + Send + Sync>;
#[cfg(target_arch = "wasm32")]
type ItemCheck = Arc<dyn Fn(Val) -> Result<Val, CallError>>;
#[cfg(not(target_arch = "wasm32"))]
type ItemFilter = Arc<dyn Fn(&Val) -> bool + Send + Sync>;
#[cfg(target_arch = "wasm32")]
type ItemFilter = Arc<dyn Fn(&Val) -> bool>;
#[cfg(not(target_arch = "wasm32"))]
type ChunkMap = Arc<dyn Fn(Vec<u8>) -> Vec<u8> + Send + Sync>;
#[cfg(target_arch = "wasm32")]
type ChunkMap = Arc<dyn Fn(Vec<u8>) -> Vec<u8>>;
#[cfg(not(target_arch = "wasm32"))]
type ChunkFlushFn = Arc<dyn Fn() -> Vec<u8> + Send + Sync>;
#[cfg(target_arch = "wasm32")]
type ChunkFlushFn = Arc<dyn Fn() -> Vec<u8>>;

struct ChunkFlush {
    callback: ChunkFlushFn,
    called: AtomicBool,
}

impl ChunkFlush {
    fn call_once(&self) -> Option<Vec<u8>> {
        (!self.called.swap(true, Ordering::AcqRel)).then(|| (self.callback)())
    }
}

#[derive(Clone)]
enum Transform {
    MapItems(ItemMap),
    CheckItems(ItemCheck),
    FilterItems(ItemFilter),
    MapChunks {
        map: ChunkMap,
        flush: Option<Arc<ChunkFlush>>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamEnd {
    Open,
    Closed,
    ReaderClosed,
    Aborted,
    Abandoned,
}

/// An opaque, cloneable reference to a WIT value stream.
#[derive(Clone)]
pub struct StreamHandle {
    id: u64,
    state: Arc<Mutex<StreamState>>,
    generation: Option<Arc<dyn CompiledComponent>>,
    transforms: Vec<Transform>,
    item_encoder: Option<ItemEncoder>,
    byte_stream: bool,
}

impl StreamHandle {
    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "browser stream state uses the engine-neutral Arc handle representation"
        )
    )]
    fn new(
        chunks: VecDeque<StreamChunk>,
        end: StreamEnd,
        writers: usize,
        byte_stream: bool,
    ) -> Self {
        Self {
            id: NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed),
            state: Arc::new(Mutex::new(StreamState {
                chunks,
                end,
                reader_taken: false,
                reader_waker: None,
                writers,
            })),
            generation: None,
            transforms: Vec::new(),
            item_encoder: None,
            byte_stream,
        }
    }

    /// Returns the id used to correlate this stream's lifecycle events.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Reports whether this handle carries chunked bytes rather than `Val` items.
    #[doc(hidden)]
    #[must_use]
    pub const fn is_byte_stream(&self) -> bool {
        self.byte_stream
    }

    /// Replaces this handle with an empty stream and returns its previous value.
    #[must_use]
    pub fn take(&mut self) -> Self {
        let replacement = Self::new(VecDeque::new(), StreamEnd::Closed, 0, self.byte_stream);
        std::mem::replace(self, replacement)
    }

    /// Closes this stream's read end without knowing its item type.
    #[doc(hidden)]
    pub fn __close_reader(&self) {
        let mut state = self.state();
        if state.end == StreamEnd::Open {
            state.end = StreamEnd::ReaderClosed;
            state.chunks.clear();
        }
    }

    /// Maps each engine-neutral item when the stream is read.
    #[must_use]
    pub fn map_items(mut self, map: impl Fn(Val) -> Val + HostBound + 'static) -> Self {
        self.transforms.push(Transform::MapItems(Arc::new(map)));
        self
    }

    /// Maps each item when the stream is read, failing the read with the first refused item.
    ///
    /// This runtime-internal method is not part of the public API and may change in any release.
    #[doc(hidden)]
    #[must_use]
    pub fn __check_items(
        mut self,
        check: impl Fn(Val) -> Result<Val, CallError> + HostBound + 'static,
    ) -> Self {
        self.transforms.push(Transform::CheckItems(Arc::new(check)));
        self
    }

    /// Keeps engine-neutral items that satisfy `predicate` when the stream is read.
    ///
    /// ```
    /// # extern crate wasm_junction_core as wasm_junction;
    /// use wasm_junction::{InputStream, OutputStream, StreamHandle, Val};
    ///
    /// let stream = OutputStream::from_items(["public".to_owned(), ".hidden".to_owned()]);
    /// let visible = StreamHandle::from(stream).filter_items(|item| {
    ///     !matches!(item, Val::String(name) if name.starts_with('.'))
    /// });
    /// let _reader = InputStream::<String>::from_handle(visible)?;
    /// # Ok::<(), wasm_junction::StreamError>(())
    /// ```
    #[must_use]
    pub fn filter_items(mut self, predicate: impl Fn(&Val) -> bool + HostBound + 'static) -> Self {
        self.transforms
            .push(Transform::FilterItems(Arc::new(predicate)));
        self
    }

    /// Maps each byte chunk when the stream is read.
    #[must_use]
    pub fn map_chunks(self, map: impl Fn(Vec<u8>) -> Vec<u8> + HostBound + 'static) -> Self {
        self.with_chunk_transform(Arc::new(map), None)
    }

    /// Maps each byte chunk and emits buffered bytes when the stream ends cleanly.
    ///
    /// `flush` runs exactly once after the source closes, and does not run when the stream is
    /// aborted or its reader is closed or abandoned. Empty flush output is omitted.
    /// Middleware that observes the same stream at more than one call boundary adds one flush per
    /// hop, so match only the import or export boundary that should transform it.
    ///
    /// ```
    /// # extern crate wasm_junction_core as wasm_junction;
    /// # use std::future::Future;
    /// # use std::task::{Context, Poll, Waker};
    /// use wasm_junction::{InputStream, OutputStream, StreamError, StreamHandle};
    ///
    /// # fn block_on<F: Future>(future: F) -> F::Output {
    /// #     let mut future = std::pin::pin!(future);
    /// #     match future.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
    /// #         Poll::Ready(output) => output,
    /// #         Poll::Pending => panic!("future unexpectedly suspended"),
    /// #     }
    /// # }
    /// # fn main() -> Result<(), StreamError> {
    /// let handle = StreamHandle::from(OutputStream::from_bytes(b"prefix "))
    ///     .map_chunks_with_flush(|chunk| chunk, || b"suffix".to_vec());
    /// let bytes = block_on(InputStream::try_from(handle)?.read_all())?;
    /// assert_eq!(bytes, b"prefix suffix");
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn map_chunks_with_flush(
        self,
        map: impl Fn(Vec<u8>) -> Vec<u8> + HostBound + 'static,
        flush: impl Fn() -> Vec<u8> + HostBound + 'static,
    ) -> Self {
        self.with_chunk_transform(Arc::new(map), Some(Arc::new(flush)))
    }

    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "browser flush callbacks share the engine-neutral Arc transform representation"
        )
    )]
    fn with_chunk_transform(mut self, map: ChunkMap, flush: Option<ChunkFlushFn>) -> Self {
        self.transforms.push(Transform::MapChunks {
            map,
            flush: flush.map(|callback| {
                Arc::new(ChunkFlush {
                    callback,
                    called: AtomicBool::new(false),
                })
            }),
        });
        self
    }

    /// Keeps the component generation that returned this stream alive while the handle exists.
    ///
    /// # Errors
    ///
    /// Returns an error if another component generation already owns the stream.
    #[doc(hidden)]
    pub fn pin_generation(
        &mut self,
        generation: Arc<dyn CompiledComponent>,
    ) -> Result<(), CallError> {
        match &self.generation {
            None => {
                self.generation = Some(generation);
                Ok(())
            }
            Some(current) if Arc::ptr_eq(current, &generation) => Ok(()),
            Some(_) => Err(CallError::refused(
                "stream belongs to another component generation",
            )),
        }
    }

    fn state(&self) -> MutexGuard<'_, StreamState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Debug for StreamHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StreamHandle")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl PartialEq for StreamHandle {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for StreamHandle {}

/// A stream consumed by a host provider.
pub struct InputStream<T = u8> {
    handle: StreamHandle,
    finished: bool,
    decoder: ItemDecoder<T>,
}

impl<T> Debug for InputStream<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InputStream")
            .field("handle", &self.handle)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl<T: TryFrom<Val, Error = TypeError> + 'static> InputStream<T> {
    /// Claims the single reader for an opaque stream handle.
    ///
    /// # Errors
    ///
    /// Returns an error if another reader already claimed the stream.
    pub fn from_handle(handle: StreamHandle) -> Result<Self, StreamError> {
        Self::with_decoder(handle, |value| {
            T::try_from(value).map_err(|error| StreamError::shape(error.to_string()))
        })
    }
}

impl<T: 'static> InputStream<T> {
    /// Claims a stream using a generated value decoder.
    ///
    /// # Errors
    ///
    /// Returns an error if another reader already claimed the stream.
    #[doc(hidden)]
    pub fn __from_handle_with(
        handle: StreamHandle,
        decoder: impl Fn(Val) -> Result<T, CallError> + HostBound + 'static,
    ) -> Result<Self, StreamError> {
        Self::with_decoder(handle, move |value| {
            decoder(value).map_err(|error| StreamError::shape(error.to_string()))
        })
    }

    fn with_decoder(
        handle: StreamHandle,
        decoder: impl Fn(Val) -> Result<T, StreamError> + HostBound + 'static,
    ) -> Result<Self, StreamError> {
        {
            let mut state = handle.state();
            if state.reader_taken {
                return Err(StreamError::already_read());
            }
            state.reader_taken = true;
        }
        Ok(Self {
            handle,
            finished: false,
            decoder: Arc::new(decoder),
        })
    }

    /// Reads the next available chunk, or `None` after a clean end of stream.
    ///
    /// # Errors
    ///
    /// Returns an error if the stream cannot be read.
    pub async fn read(&mut self) -> Result<Option<Vec<T>>, StreamError> {
        let result = poll_fn(|context| {
            loop {
                let mut state = self.handle.state();
                if let Some(chunk) = state.chunks.pop_front() {
                    drop(state);
                    let chunk = match apply_transforms(
                        chunk,
                        self.handle.item_encoder.as_ref(),
                        &self.handle.transforms,
                    ) {
                        Ok(Some(chunk)) => chunk,
                        Ok(None) => continue,
                        Err(error) => return Poll::Ready(Err(error)),
                    };
                    return Poll::Ready(decode_chunk(chunk, &self.decoder).map(Some));
                }
                return match state.end {
                    StreamEnd::Open => {
                        state.reader_waker = Some(context.waker().clone());
                        Poll::Pending
                    }
                    StreamEnd::Closed => {
                        drop(state);
                        match flush_transforms(
                            self.handle.item_encoder.as_ref(),
                            &self.handle.transforms,
                        ) {
                            Ok(Some(chunk)) => {
                                Poll::Ready(decode_chunk(chunk, &self.decoder).map(Some))
                            }
                            Ok(None) => Poll::Ready(Ok(None)),
                            Err(error) => Poll::Ready(Err(error)),
                        }
                    }
                    StreamEnd::ReaderClosed | StreamEnd::Abandoned => Poll::Ready(Ok(None)),
                    StreamEnd::Aborted => Poll::Ready(Err(StreamError::aborted())),
                };
            }
        })
        .await;
        self.finished = !matches!(result, Ok(Some(_)));
        result
    }

    /// Collects every remaining chunk into one item vector.
    ///
    /// # Errors
    ///
    /// Returns an error rather than silently truncating a stream whose invocation ended early.
    pub async fn read_all(mut self) -> Result<Vec<T>, StreamError> {
        let mut items = Vec::new();
        while let Some(chunk) = self.read().await? {
            items.extend(chunk);
        }
        Ok(items)
    }
    /// Releases this reader back into an opaque handle for an engine boundary transfer.
    #[doc(hidden)]
    #[must_use]
    pub fn into_handle(mut self) -> StreamHandle {
        self.handle.state().reader_taken = false;
        self.finished = true;
        self.handle.clone()
    }

    /// Closes the reader while preserving the reason for subsequent writer failures.
    #[doc(hidden)]
    pub fn close_reader(mut self) {
        self.handle.__close_reader();
        self.finished = true;
    }
}

impl<T> Drop for InputStream<T> {
    fn drop(&mut self) {
        if !self.finished {
            let mut state = self.handle.state();
            if state.end == StreamEnd::Open {
                state.end = StreamEnd::Abandoned;
                state.chunks.clear();
            }
        }
    }
}

impl TryFrom<StreamHandle> for InputStream<u8> {
    type Error = StreamError;

    fn try_from(handle: StreamHandle) -> Result<Self, Self::Error> {
        Self::from_handle(handle)
    }
}

impl TryFrom<Val> for InputStream<u8> {
    type Error = TypeError;

    fn try_from(value: Val) -> Result<Self, Self::Error> {
        let Val::Stream(handle) = value else {
            return Err(TypeError::new("expected stream"));
        };
        Self::from_handle(handle).map_err(|error| TypeError::new(error.to_string()))
    }
}

impl TryFrom<&Val> for InputStream<u8> {
    type Error = TypeError;

    fn try_from(value: &Val) -> Result<Self, Self::Error> {
        let Val::Stream(handle) = value else {
            return Err(TypeError::new("expected stream"));
        };
        Self::from_handle(handle.clone()).map_err(|error| TypeError::new(error.to_string()))
    }
}

/// A stream produced by a host provider.
pub struct OutputStream<T = u8>(StreamHandle, PhantomData<T>);

impl<T> Debug for OutputStream<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OutputStream")
            .field("handle", &self.0)
            .finish_non_exhaustive()
    }
}

impl OutputStream<u8> {
    /// Creates a stream containing one byte chunk and a clean end marker.
    #[must_use]
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self(
            StreamHandle::new(
                VecDeque::from([StreamChunk::Bytes(bytes.into())]),
                StreamEnd::Closed,
                0,
                true,
            ),
            PhantomData,
        )
    }
}

impl<T: HostBound + 'static> OutputStream<T> {
    /// Creates a stream containing the supplied items and a clean end marker.
    #[must_use]
    pub fn from_items(items: impl IntoIterator<Item = T>) -> Self {
        Self(
            StreamHandle::new(
                VecDeque::from([encode_chunk(items.into_iter().collect())]),
                StreamEnd::Closed,
                0,
                TypeId::of::<T>() == TypeId::of::<u8>(),
            ),
            PhantomData,
        )
    }

    /// Creates an open stream and the writer used to produce its chunks.
    ///
    /// The channel is unbounded. A slow or absent reader leaves every written chunk buffered in
    /// memory until it is read or the reader is dropped.
    #[must_use]
    pub fn channel() -> (OutputStreamWriter<T>, Self) {
        let handle = StreamHandle::new(
            VecDeque::new(),
            StreamEnd::Open,
            1,
            TypeId::of::<T>() == TypeId::of::<u8>(),
        );
        (
            OutputStreamWriter(handle.clone(), PhantomData),
            Self(handle, PhantomData),
        )
    }

    /// Attaches a generated item encoder and releases the opaque handle.
    #[doc(hidden)]
    #[must_use]
    pub fn __into_handle_with(
        self,
        encoder: impl Fn(T) -> Result<Val, CallError> + HostBound + 'static,
    ) -> StreamHandle {
        let mut handle = self.0;
        if !handle.byte_stream {
            handle.item_encoder = Some(Arc::new(move |items| {
                let items = items.downcast::<Vec<T>>().map_err(|_| {
                    StreamError::shape("stream item type does not match its encoder")
                })?;
                items
                    .into_iter()
                    .map(|item| {
                        encoder(item).map_err(|error| StreamError::shape(error.to_string()))
                    })
                    .collect()
            }));
        }
        handle
    }
}

/// A cloneable producer for an [`OutputStream`].
pub struct OutputStreamWriter<T = u8>(StreamHandle, PhantomData<T>);

impl<T> Debug for OutputStreamWriter<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OutputStreamWriter")
            .field("handle", &self.0)
            .finish_non_exhaustive()
    }
}

impl<T> Clone for OutputStreamWriter<T> {
    fn clone(&self) -> Self {
        self.0.state().writers += 1;
        Self(self.0.clone(), PhantomData)
    }
}

impl<T: HostBound + 'static> OutputStreamWriter<T> {
    /// Appends one chunk without blocking on the reader.
    ///
    /// The channel is unbounded, so a slow or absent reader leaves every written chunk buffered
    /// in memory until it is read or the reader is dropped.
    ///
    /// # Errors
    ///
    /// Returns an error if the reader abandoned the stream or the stream was aborted.
    pub async fn write(&self, chunk: impl Into<Vec<T>>) -> Result<(), StreamError> {
        let (result, waker) = {
            let mut state = self.0.state();
            match state.end {
                StreamEnd::Open => {
                    state.chunks.push_back(encode_chunk(chunk.into()));
                    (Ok(()), state.reader_waker.take())
                }
                StreamEnd::Closed => (Err(StreamError::closed()), None),
                StreamEnd::ReaderClosed => (Err(StreamError::reader_closed()), None),
                StreamEnd::Aborted => (Err(StreamError::aborted()), None),
                StreamEnd::Abandoned => (Err(StreamError::abandoned()), None),
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        std::future::ready(result).await
    }

    /// Marks the stream as cut off and wakes its reader.
    pub fn abort(&self) {
        let waker = {
            let mut state = self.0.state();
            if state.end == StreamEnd::Open {
                state.end = StreamEnd::Aborted;
                state.reader_waker.take()
            } else {
                None
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> Drop for OutputStreamWriter<T> {
    fn drop(&mut self) {
        let waker = {
            let mut state = self.0.state();
            state.writers -= 1;
            if state.writers == 0 && state.end == StreamEnd::Open {
                state.end = StreamEnd::Closed;
                state.reader_waker.take()
            } else {
                None
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T: Into<Val> + HostBound + 'static> From<OutputStream<T>> for StreamHandle {
    fn from(stream: OutputStream<T>) -> Self {
        stream.__into_handle_with(|item| Ok(item.into()))
    }
}

impl<T: Into<Val> + HostBound + 'static> From<OutputStream<T>> for Val {
    fn from(stream: OutputStream<T>) -> Self {
        Self::Stream(stream.into())
    }
}

fn encode_chunk<T: HostBound + 'static>(items: Vec<T>) -> StreamChunk {
    let items: ErasedItems = Box::new(items);
    match items.downcast::<Vec<u8>>() {
        Ok(bytes) => StreamChunk::Bytes(*bytes),
        Err(items) => StreamChunk::Items(items),
    }
}

fn apply_transforms(
    mut chunk: StreamChunk,
    item_encoder: Option<&ItemEncoder>,
    transforms: &[Transform],
) -> Result<Option<StreamChunk>, StreamError> {
    chunk = match chunk {
        StreamChunk::Items(items) => {
            let encoder = item_encoder
                .ok_or_else(|| StreamError::shape("stream items have no value encoder"))?;
            StreamChunk::Values(encoder(items)?)
        }
        chunk => chunk,
    };
    for transform in transforms {
        chunk = match (transform, chunk) {
            (Transform::MapChunks { map, .. }, StreamChunk::Bytes(bytes)) => {
                StreamChunk::Bytes(map(bytes))
            }
            (Transform::MapChunks { .. }, StreamChunk::Values(_) | StreamChunk::Items(_)) => {
                return Err(StreamError::shape("expected byte stream"));
            }
            (Transform::MapItems(map), chunk) => StreamChunk::Values(
                chunk
                    .into_values()?
                    .into_iter()
                    .map(|item| map(item))
                    .collect(),
            ),
            (Transform::CheckItems(check), chunk) => StreamChunk::Values(
                chunk
                    .into_values()?
                    .into_iter()
                    .map(|item| check(item).map_err(|error| StreamError(error.to_string())))
                    .collect::<Result<_, _>>()?,
            ),
            (Transform::FilterItems(predicate), chunk) => StreamChunk::Values(
                chunk
                    .into_values()?
                    .into_iter()
                    .filter(|item| predicate(item))
                    .collect(),
            ),
        };
    }
    Ok((!chunk.is_empty()).then_some(chunk))
}

fn flush_transforms(
    item_encoder: Option<&ItemEncoder>,
    transforms: &[Transform],
) -> Result<Option<StreamChunk>, StreamError> {
    for (index, transform) in transforms.iter().enumerate() {
        let Transform::MapChunks {
            flush: Some(flush), ..
        } = transform
        else {
            continue;
        };
        let Some(bytes) = flush.call_once().filter(|bytes| !bytes.is_empty()) else {
            continue;
        };
        if let Some(chunk) = apply_transforms(
            StreamChunk::Bytes(bytes),
            item_encoder,
            &transforms[index + 1..],
        )? {
            return Ok(Some(chunk));
        }
    }
    Ok(None)
}

impl StreamChunk {
    fn into_values(self) -> Result<Vec<Val>, StreamError> {
        match self {
            Self::Bytes(bytes) => Ok(bytes.into_iter().map(Val::U8).collect()),
            Self::Values(values) => Ok(values),
            Self::Items(_) => Err(StreamError::shape("stream items have no value encoder")),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Bytes(bytes) => bytes.is_empty(),
            Self::Values(values) => values.is_empty(),
            Self::Items(_) => false,
        }
    }
}

fn decode_chunk<T: 'static>(
    chunk: StreamChunk,
    decoder: &ItemDecoder<T>,
) -> Result<Vec<T>, StreamError> {
    match chunk {
        StreamChunk::Bytes(bytes) => (Box::new(bytes) as Box<dyn Any>)
            .downcast::<Vec<T>>()
            .map(|items| *items)
            .map_err(|_| StreamError::shape("expected value stream")),
        StreamChunk::Values(values) => values.into_iter().map(|value| decoder(value)).collect(),
        StreamChunk::Items(items) => items
            .downcast::<Vec<T>>()
            .map(|items| *items)
            .map_err(|_| StreamError::shape("stream item type does not match its reader")),
    }
}

/// A failure to read from or write to a stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamError(String);

impl StreamError {
    fn aborted() -> Self {
        Self("stream was aborted when its invocation ended".to_owned())
    }

    fn already_read() -> Self {
        Self("stream already has a reader".to_owned())
    }

    fn closed() -> Self {
        Self("stream is closed".to_owned())
    }

    fn reader_closed() -> Self {
        Self("stream reader is closed".to_owned())
    }

    fn abandoned() -> Self {
        Self("stream reader abandoned the stream".to_owned())
    }

    fn shape(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl Display for StreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for StreamError {}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Waker};

    use super::*;

    #[test]
    fn input_stream_debug_names_its_handle() {
        let handle = StreamHandle::from(OutputStream::from_bytes(b"hello"));
        let id = handle.id();
        let input = InputStream::<u8>::from_handle(handle).unwrap();

        assert!(format!("{input:?}").contains(&format!("id: {id}")));
    }

    #[test]
    fn output_stream_debug_names_its_handle() {
        let output = OutputStream::from_bytes(b"hello");

        assert!(format!("{output:?}").contains("StreamHandle"));
    }

    #[test]
    fn output_stream_writer_debug_names_its_handle() {
        let (writer, _output) = OutputStream::<u8>::channel();

        assert!(format!("{writer:?}").contains("StreamHandle"));
    }

    #[derive(Debug, PartialEq)]
    struct Note {
        text: String,
    }

    impl From<Note> for Val {
        fn from(note: Note) -> Self {
            Self::Record(vec![("text".to_owned(), note.text.into())])
        }
    }

    impl TryFrom<Val> for Note {
        type Error = TypeError;

        fn try_from(value: Val) -> Result<Self, Self::Error> {
            let Val::Record(fields) = value else {
                return Err(TypeError::new("expected note"));
            };
            let [(name, value)] = <[(String, Val); 1]>::try_from(fields)
                .map_err(|_| TypeError::new("expected note"))?;
            if name != "text" {
                return Err(TypeError::new("expected note text"));
            }
            Ok(Self {
                text: String::try_from(value)?,
            })
        }
    }

    fn ready<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("future unexpectedly suspended"),
        }
    }

    #[test]
    fn byte_stream_has_one_reader() {
        let value = Val::from(OutputStream::from_bytes(b"hello"));
        let mut input = InputStream::try_from(value.clone()).unwrap();
        assert_eq!(ready(input.read()).unwrap(), Some(b"hello".to_vec()));
        assert_eq!(ready(input.read()).unwrap(), None);

        let Err(error) = InputStream::try_from(value) else {
            panic!("cloned handle gained another reader");
        };
        assert_eq!(error.to_string(), "stream already has a reader");

        let handle = input.into_handle();
        assert!(InputStream::try_from(handle).is_ok());
    }

    #[test]
    fn value_stream_preserves_item_order_and_reports_wrong_shapes() {
        let output = OutputStream::from_items([
            Note {
                text: "first".to_owned(),
            },
            Note {
                text: "second".to_owned(),
            },
        ]);
        let mut input = InputStream::<Note>::from_handle(StreamHandle::from(output)).unwrap();
        assert_eq!(
            ready(input.read()).unwrap(),
            Some(vec![
                Note {
                    text: "first".to_owned()
                },
                Note {
                    text: "second".to_owned()
                }
            ])
        );
        assert_eq!(ready(input.read()).unwrap(), None);

        let output = OutputStream::from_items(["not a note".to_owned()]);
        let mut input = InputStream::<Note>::from_handle(StreamHandle::from(output)).unwrap();
        assert_eq!(
            ready(input.read()).unwrap_err().to_string(),
            "expected note"
        );
    }

    #[test]
    fn resource_stream_preserves_handles() {
        let resources = [
            crate::Resource::__owned("example:notes/store@1.0.0", "note", 3),
            crate::Resource::__owned("example:notes/store@1.0.0", "note", 5),
        ];
        let input = InputStream::<crate::Resource>::from_handle(StreamHandle::from(
            OutputStream::from_items(resources.clone()),
        ))
        .unwrap();
        assert_eq!(ready(input.read_all()).unwrap(), resources);
    }

    #[test]
    fn a_refused_item_fails_the_read_that_reaches_it() {
        let (writer, output) = OutputStream::<String>::channel();
        let handle = StreamHandle::from(output).__check_items(|item| match &item {
            Val::String(note) if note.starts_with("secret") => {
                Err(CallError::unavailable(format!("note `{note}` is sealed")))
            }
            _ => Ok(Val::String(format!("checked {}", item_text(&item)))),
        });
        let mut input = InputStream::<String>::from_handle(handle).unwrap();

        ready(writer.write(["draft".to_owned()])).unwrap();
        assert_eq!(
            ready(input.read()).unwrap(),
            Some(vec!["checked draft".to_owned()])
        );
        ready(writer.write(["summary".to_owned(), "secret plan".to_owned()])).unwrap();
        assert_eq!(
            ready(input.read()).unwrap_err().to_string(),
            "note `secret plan` is sealed"
        );
    }

    fn item_text(item: &Val) -> &str {
        match item {
            Val::String(text) => text,
            _ => "",
        }
    }

    #[test]
    fn transforms_are_pull_based_and_preserve_end_and_abort() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let handle = StreamHandle::from(OutputStream::from_items([
            "first".to_owned(),
            "hidden".to_owned(),
            "last".to_owned(),
        ]))
        .map_items(move |item| {
            observed.fetch_add(1, Ordering::Relaxed);
            item
        })
        .filter_items(|item| item != &Val::String("hidden".to_owned()));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let input = InputStream::<String>::from_handle(handle).unwrap();
        assert_eq!(
            ready(input.read_all()).unwrap(),
            ["first".to_owned(), "last".to_owned()]
        );
        assert_eq!(calls.load(Ordering::Relaxed), 3);

        let handle =
            StreamHandle::from(OutputStream::from_bytes(b"quiet")).map_chunks(|mut bytes| {
                bytes.make_ascii_uppercase();
                bytes
            });
        let input = InputStream::try_from(handle).unwrap();
        assert_eq!(ready(input.read_all()).unwrap(), b"QUIET");

        let handle = StreamHandle::from(OutputStream::from_bytes([1, 2])).map_items(|item| {
            let Val::U8(byte) = item else {
                panic!("byte stream exposed a non-byte item")
            };
            Val::U8(byte + 1)
        });
        let input = InputStream::try_from(handle).unwrap();
        assert_eq!(ready(input.read_all()).unwrap(), [2, 3]);

        let handle =
            StreamHandle::from(OutputStream::from_items([7_u32])).map_chunks(|bytes| bytes);
        let mut input = InputStream::<u32>::from_handle(handle).unwrap();
        assert_eq!(
            ready(input.read()).unwrap_err().to_string(),
            "expected byte stream"
        );

        let (writer, output) = OutputStream::<u32>::channel();
        let mut input =
            InputStream::<u32>::from_handle(StreamHandle::from(output).filter_items(|_| true))
                .unwrap();
        writer.abort();
        assert_eq!(ready(input.read()), Err(StreamError::aborted()));
    }

    #[test]
    fn flushing_transform_emits_held_bytes_once_only_at_a_clean_end() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let handle = StreamHandle::from(OutputStream::from_bytes(b"ada@exa"))
            .map_chunks_with_flush(
                |_| Vec::new(),
                move || {
                    observed.fetch_add(1, Ordering::Relaxed);
                    b"ada@exa".to_vec()
                },
            );
        let mut input = InputStream::try_from(handle).unwrap();
        assert_eq!(ready(input.read()).unwrap(), Some(b"ada@exa".to_vec()));
        assert_eq!(ready(input.read()).unwrap(), None);
        assert_eq!(ready(input.read()).unwrap(), None);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let (writer, output) = OutputStream::channel();
        let handle = StreamHandle::from(output).map_chunks_with_flush(
            |_| Vec::new(),
            move || {
                observed.fetch_add(1, Ordering::Relaxed);
                b"lost".to_vec()
            },
        );
        let mut input = InputStream::try_from(handle).unwrap();
        ready(writer.write(b"held")).unwrap();
        writer.abort();
        assert_eq!(ready(input.read()), Err(StreamError::aborted()));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn flushing_transforms_compose_in_order() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let first = order.clone();
        let second = order.clone();
        let handle = StreamHandle::from(OutputStream::from_bytes(b"body "))
            .map_chunks_with_flush(
                |chunk| chunk,
                move || {
                    first.lock().unwrap().push("first");
                    b"first ".to_vec()
                },
            )
            .map_chunks(|mut chunk| {
                chunk.make_ascii_uppercase();
                chunk
            })
            .map_chunks_with_flush(
                |mut chunk| {
                    chunk.push(b'!');
                    chunk
                },
                move || {
                    second.lock().unwrap().push("second");
                    b"second".to_vec()
                },
            );
        let input = InputStream::try_from(handle).unwrap();
        assert_eq!(ready(input.read_all()).unwrap(), b"BODY !FIRST !second");
        assert_eq!(*order.lock().unwrap(), ["first", "second"]);
    }

    #[test]
    fn empty_flush_does_not_add_a_chunk() {
        let handle = StreamHandle::from(OutputStream::from_bytes(b"body"))
            .map_chunks_with_flush(|chunk| chunk, Vec::new);
        let mut input = InputStream::try_from(handle).unwrap();
        assert_eq!(ready(input.read()).unwrap(), Some(b"body".to_vec()));
        assert_eq!(ready(input.read()).unwrap(), None);
    }

    #[test]
    fn erased_handles_report_byte_shape_and_close_readers() {
        let bytes = StreamHandle::from(OutputStream::from_bytes(b"bytes"));
        assert!(bytes.is_byte_stream());

        let (writer, output) = OutputStream::<u32>::channel();
        let values = StreamHandle::from(output);
        assert!(!values.is_byte_stream());
        values.__close_reader();
        assert_eq!(ready(writer.write([1])), Err(StreamError::reader_closed()));
    }

    #[test]
    fn channel_delivers_chunks_and_reports_close_or_abort() {
        let (writer, output) = OutputStream::channel();
        let second = writer.clone();
        let mut input = InputStream::try_from(StreamHandle::from(output)).unwrap();
        ready(writer.write(b"hello ")).unwrap();
        drop(writer);
        ready(second.write(b"world")).unwrap();
        assert_eq!(ready(input.read()).unwrap(), Some(b"hello ".to_vec()));
        assert_eq!(ready(input.read()).unwrap(), Some(b"world".to_vec()));
        drop(second);
        assert_eq!(ready(input.read()).unwrap(), None);

        let (writer, output) = OutputStream::channel();
        let input = InputStream::try_from(StreamHandle::from(output)).unwrap();
        drop(input);
        assert_eq!(ready(writer.write(b"late")), Err(StreamError::abandoned()));

        let (writer, output) = OutputStream::channel();
        InputStream::try_from(StreamHandle::from(output))
            .unwrap()
            .close_reader();
        assert_eq!(
            ready(writer.write(b"late")),
            Err(StreamError::reader_closed())
        );

        let (writer, output) = OutputStream::channel();
        let mut input = InputStream::try_from(StreamHandle::from(output)).unwrap();
        writer.abort();
        assert_eq!(ready(input.read()), Err(StreamError::aborted()));
        assert_eq!(ready(writer.write(b"late")), Err(StreamError::aborted()));
    }
}
