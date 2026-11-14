use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use wasm_junction::__engine::Engine;
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{
    App, BoxFuture, Call, CallContext, CallError, Component, InputStream, Loaded, Response, Val,
    Vals,
};

use crate::instantiations::CountedEngine;
use crate::{FixtureError, STREAM_HOST, STREAM_PROBE, stream_component};

/// The journal read before the lifecycle change, at least one of the guest's 4 KiB writes.
const READ_FIRST: usize = 4096;

#[derive(Default)]
struct JournalState {
    journal: Option<InputStream>,
    pages: usize,
    wakers: Vec<Waker>,
}

/// A host that keeps the journal a guest streams to it, as a log collector would, and paces the
/// guest: each `checkpoint` waits for the host to ask for another page.
#[derive(Clone, Default)]
struct JournalHost(Arc<Mutex<JournalState>>);

impl JournalHost {
    fn lock(&self) -> MutexGuard<'_, JournalState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self) -> Option<InputStream> {
        self.lock().journal.take()
    }

    fn grant(&self, pages: usize) {
        let wakers = {
            let mut state = self.lock();
            state.pages = state.pages.saturating_add(pages);
            std::mem::take(&mut state.wakers)
        };
        wakers.into_iter().for_each(Waker::wake);
    }

    async fn next_page(&self) {
        poll_fn(|context| {
            let mut state = self.lock();
            if state.pages > 0 {
                state.pages -= 1;
                Poll::Ready(())
            } else {
                state.wakers.push(context.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }
}

impl Provider for JournalHost {
    fn call<'a>(
        &'a self,
        _context: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            match call.function() {
                "audit" => {
                    let journal = InputStream::try_from(call.args().get("lines")?.clone())?;
                    self.lock().journal = Some(journal);
                }
                "checkpoint" => self.next_page().await,
                function => {
                    return Err(CallError::refused(format!(
                        "the journal host does not serve `{function}`"
                    )));
                }
            }
            Ok(call.respond_with(None)?)
        })
    }
}

/// The journal's byte at `offset`, matching the pattern the stream guest writes.
fn journal_byte(offset: usize) -> u8 {
    u8::try_from(offset % 251).unwrap_or_default()
}

fn expect_journal_prefix(read: &[u8]) -> Result<(), FixtureError> {
    match read
        .iter()
        .enumerate()
        .find(|(offset, byte)| **byte != journal_byte(*offset))
    {
        Some((offset, _)) => Err(FixtureError::new(format!(
            "the journal is corrupt at byte {offset}"
        ))),
        None => Ok(()),
    }
}

type JournalCall<'a> = Pin<Box<dyn Future<Output = Result<Vals, CallError>> + 'a>>;

/// How a journal read ended.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    Clean,
    Aborted,
}

/// How a journal streamed across a forced unload ended, which
/// [`run_stream_across_forced_unload`] reports so a test can tell which path its engine took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForcedUnloadEnd {
    /// The whole journal arrived, and the call that wrote it finished on the unloaded version.
    Intact,
    /// The journal ended aborted after an intact prefix.
    Aborted,
}

/// A guest call streaming a journal to the host, and what the host has read of it.
struct Journal<'a> {
    host: JournalHost,
    call: JournalCall<'a>,
    returned: Option<Result<Vals, CallError>>,
    reader: Option<InputStream>,
    read: Vec<u8>,
}

impl<'a> Journal<'a> {
    /// Starts a journal of `size` bytes and polls the call until the host holds the journal.
    async fn open(
        streams: &'a Loaded,
        host: &JournalHost,
        size: u32,
    ) -> Result<Self, FixtureError> {
        host.grant(1);
        let mut journal = Self {
            host: host.clone(),
            call: Box::pin(streams.call(STREAM_PROBE, "journal", vec![Val::U32(size)])),
            returned: None,
            reader: None,
            read: Vec::new(),
        };
        poll_fn(|context| {
            if let Poll::Ready(result) = journal.call.as_mut().poll(context) {
                return Poll::Ready(Err(FixtureError::new(format!(
                    "the journal call returned before the host held its journal: {result:?}"
                ))));
            }
            journal.reader = host.take();
            if journal.reader.is_some() {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await?;
        Ok(journal)
    }

    /// Reads while the call runs, until at least `until` bytes arrived or the journal ended.
    async fn read_until(&mut self, until: usize) -> Result<Option<Ended>, FixtureError> {
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| FixtureError::new("the journal reader was dropped"))?;
        while self.read.len() < until {
            let chunk = {
                let mut next = std::pin::pin!(reader.read());
                poll_fn(|context| {
                    if self.returned.is_none()
                        && let Poll::Ready(result) = self.call.as_mut().poll(context)
                    {
                        self.returned = Some(result);
                    }
                    next.as_mut().poll(context)
                })
                .await
            };
            match chunk {
                Ok(Some(chunk)) => {
                    self.read.extend(chunk);
                    self.host.grant(1);
                }
                Ok(None) => return Ok(Some(Ended::Clean)),
                Err(_) => return Ok(Some(Ended::Aborted)),
            }
        }
        expect_journal_prefix(&self.read)?;
        Ok(None)
    }

    /// Polls the call to its end and returns what it returned.
    async fn returned(mut self) -> Result<Vals, CallError> {
        match self.returned.take() {
            Some(result) => result,
            None => self.call.await,
        }
    }
}

/// Loads the stream guest on a counting engine with a host that keeps the journals it streams.
async fn journal_app<E: Engine + 'static>(
    engine: E,
) -> Result<(CountedEngine<E>, Loaded, JournalHost), FixtureError> {
    let engine = CountedEngine::new(engine);
    let host = JournalHost::default();
    let app = App::builder()
        .__custom_engine(engine.clone())
        .build()
        .map_err(FixtureError::source)?;
    let streams = app
        .load("streams", journal_component()?)
        .link(provided(STREAM_HOST, host.clone()))
        .await
        .map_err(FixtureError::source)?;
    Ok((engine, streams, host))
}

fn journal_component() -> Result<Component, FixtureError> {
    Component::from_bytes(stream_component()).map_err(FixtureError::source)
}

/// Reads part of a 64 KiB journal a component streams to the host, force-unloads the component,
/// then reads the rest.
///
/// The journal must either arrive whole and intact, with the call that wrote it finishing on the
/// unloaded version, or end aborted. It must never end cleanly short, which a reader would take
/// for the whole journal. Returns which of the two the engine took.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, or the journal ends cleanly but short or arrives
/// corrupt.
pub async fn run_stream_across_forced_unload(
    engine: impl Engine + 'static,
) -> Result<ForcedUnloadEnd, FixtureError> {
    const SIZE: usize = 64 * 1024;
    let (_engine, streams, host) = journal_app(engine).await?;
    let mut journal = Journal::open(&streams, &host, 64 * 1024).await?;
    if journal.read_until(READ_FIRST).await?.is_some() {
        return Err(FixtureError::new(
            "the journal ended before the component was unloaded",
        ));
    }
    streams
        .unload()
        .force()
        .await
        .map_err(FixtureError::source)?;
    match journal.read_until(SIZE + 1).await? {
        Some(Ended::Clean) if journal.read.len() == SIZE => {
            expect_journal_prefix(&journal.read)?;
            match journal.returned().await {
                Ok(written) if written == [Val::U32(64 * 1024)] => Ok(ForcedUnloadEnd::Intact),
                other => Err(FixtureError::new(format!(
                    "the whole journal arrived but its call returned {other:?}"
                ))),
            }
        }
        Some(Ended::Aborted) => {
            expect_journal_prefix(&journal.read)?;
            Ok(ForcedUnloadEnd::Aborted)
        }
        ended => Err(FixtureError::new(format!(
            "the journal ended {ended:?} after {} of {SIZE} bytes",
            journal.read.len()
        ))),
    }
}

/// Reads part of a journal a component streams to the host, reloads the component, then drops
/// the reader.
///
/// The guest must stop writing the journal and return, and the replaced version must then be
/// freed.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the guest writes the whole journal or fails, or the
/// replaced version stays alive.
pub async fn run_dropped_stream_reader_after_reload(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    const SIZE: u32 = 256 * 1024;
    let (engine, streams, host) = journal_app(engine).await?;
    let mut journal = Journal::open(&streams, &host, SIZE).await?;
    if journal.read_until(READ_FIRST).await?.is_some() {
        return Err(FixtureError::new(
            "the journal ended before the component was reloaded",
        ));
    }
    streams
        .reload(journal_component()?)
        .await
        .map_err(FixtureError::source)?;
    journal.reader = None;
    host.grant(usize::MAX);
    let written = journal.returned().await.map_err(FixtureError::source)?;
    match written.as_slice() {
        [Val::U32(written)] if *written < SIZE => {}
        other => {
            return Err(FixtureError::new(format!(
                "the guest kept writing to a dropped reader: {other:?}"
            )));
        }
    }
    streams
        .call(
            STREAM_PROBE,
            "echo-bytes",
            vec![Val::Bytes(b"note".to_vec())],
        )
        .await
        .map_err(FixtureError::source)?;
    if engine.is_alive(0) {
        Err(FixtureError::new(
            "the replaced version is still held after its journal's reader was dropped",
        ))
    } else {
        Ok(())
    }
}
