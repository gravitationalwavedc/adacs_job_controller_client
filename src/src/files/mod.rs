use crate::bundle_manager::resolve_working_directory;
use crate::db;
use crate::messaging::{
    Message, Priority, FILE_CHUNK, FILE_DOWNLOAD_DETAILS, FILE_DOWNLOAD_ERROR, FILE_LIST,
    FILE_LIST_ERROR, FILE_UPLOAD_CHUNK, FILE_UPLOAD_COMPLETE, FILE_UPLOAD_ERROR,
    PAUSE_FILE_CHUNK_STREAM, RESUME_FILE_CHUNK_STREAM, SERVER_READY,
};
use crate::websocket::get_websocket_client;
use bytes::Bytes;
use futures_util::{Sink, SinkExt, StreamExt};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, LazyLock,
};
#[cfg(test)]
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, Semaphore};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        client::IntoClientRequest,
        http::header::{HeaderValue, AUTHORIZATION},
        protocol::Message as WsMessage,
    },
};
use tracing::{debug, error, trace, warn};

const FILE_LIST_CONCURRENCY_LIMIT: usize = 4;
const DOWNLOAD_CHUNK_SIZE: usize = 64 * 1024;
const SERVER_READY_TIMEOUT_SECS: u64 = 10;
const FILE_WS_CONNECT_TIMEOUT_SECS: u64 = 10;
/// Test-only override for the `SERVER_READY` handshake timeout. When `None`
/// the production 10-second deadline applies. Tests may shrink it to
/// milliseconds to exercise the readiness timeout path deterministically.
#[cfg(test)]
static SERVER_READY_TIMEOUT_OVERRIDE: LazyLock<Mutex<Option<Duration>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
pub(crate) fn set_server_ready_timeout_for_test(timeout: Option<Duration>) {
    let mut guard = SERVER_READY_TIMEOUT_OVERRIDE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *guard = timeout;
}

#[cfg(test)]
fn server_ready_timeout() -> Duration {
    let guard = SERVER_READY_TIMEOUT_OVERRIDE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    guard.unwrap_or(Duration::from_secs(SERVER_READY_TIMEOUT_SECS))
}

#[cfg(not(test))]
fn server_ready_timeout() -> Duration {
    Duration::from_secs(SERVER_READY_TIMEOUT_SECS)
}

/// Test-only override for the file-WebSocket connect timeout. When `None`
/// the production 10-second deadline applies. Tests may shrink it to
/// milliseconds to exercise the connect-timeout path deterministically.
#[cfg(test)]
static FILE_WS_CONNECT_TIMEOUT_OVERRIDE: LazyLock<Mutex<Option<Duration>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
pub(crate) fn set_file_ws_connect_timeout_for_test(timeout: Option<Duration>) {
    let mut guard = FILE_WS_CONNECT_TIMEOUT_OVERRIDE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *guard = timeout;
}

#[cfg(test)]
fn file_ws_connect_timeout() -> Duration {
    let guard = FILE_WS_CONNECT_TIMEOUT_OVERRIDE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    guard.unwrap_or(Duration::from_secs(FILE_WS_CONNECT_TIMEOUT_SECS))
}

#[cfg(not(test))]
fn file_ws_connect_timeout() -> Duration {
    Duration::from_secs(FILE_WS_CONNECT_TIMEOUT_SECS)
}

const GRACEFUL_CLOSE_TIMEOUT_SECS: u64 = 5;

/// Test-only override for [`graceful_close_timeout`]. When `None` the
/// production five-second deadline applies. Tests may set a short duration to
/// exercise the forced-release path deterministically without wall-clock
/// sleeps. The override is scoped narrowly to the graceful-shutdown deadline;
/// it never affects readiness, connect, or transfer work.
#[cfg(test)]
static GRACEFUL_CLOSE_TIMEOUT_OVERRIDE: LazyLock<Mutex<Option<Duration>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
fn graceful_close_timeout() -> Duration {
    let guard = GRACEFUL_CLOSE_TIMEOUT_OVERRIDE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    guard.unwrap_or(Duration::from_secs(GRACEFUL_CLOSE_TIMEOUT_SECS))
}

#[cfg(not(test))]
fn graceful_close_timeout() -> Duration {
    Duration::from_secs(GRACEFUL_CLOSE_TIMEOUT_SECS)
}

#[cfg(test)]
pub(crate) fn set_graceful_close_timeout_for_test(timeout: Option<Duration>) {
    let mut guard = GRACEFUL_CLOSE_TIMEOUT_OVERRIDE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *guard = timeout;
}

/// Test-only seam that exposes the supervisor's final-send and zero-byte EOF
/// boundaries to integration tests via [`LifecycleBarrier`]. The supervisor
/// calls `arrive_and_wait` on whichever barrier is currently set so a test
/// can inject a peer terminal event between the final chunk send and the
/// zero-byte EOF read, or between the zero-byte EOF read and the
/// authoritative-result selection. The seams are no-ops when no barrier is
/// installed; production behaviour is therefore unchanged.
#[cfg(test)]
use crate::tests::fixtures::websocket_server_fixture::LifecycleBarrier;

#[cfg(test)]
use tokio::sync::mpsc;

#[cfg(test)]
static TEST_FINAL_SEND_BARRIER: LazyLock<Mutex<Option<Arc<LifecycleBarrier>>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
static TEST_ZERO_BYTE_EOF_BARRIER: LazyLock<Mutex<Option<Arc<LifecycleBarrier>>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
fn set_barrier_for_test(
    barrier_cell: &Mutex<Option<Arc<LifecycleBarrier>>>,
    barrier: Option<Arc<LifecycleBarrier>>,
) {
    let mut guard = barrier_cell.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = barrier;
}

#[cfg(test)]
pub(crate) fn set_final_send_barrier_for_test(barrier: Option<Arc<LifecycleBarrier>>) {
    set_barrier_for_test(&TEST_FINAL_SEND_BARRIER, barrier);
}

#[cfg(test)]
pub(crate) fn set_zero_byte_eof_barrier_for_test(barrier: Option<Arc<LifecycleBarrier>>) {
    set_barrier_for_test(&TEST_ZERO_BYTE_EOF_BARRIER, barrier);
}

#[cfg(test)]
async fn arrive_barrier(barrier_slot: &Mutex<Option<Arc<LifecycleBarrier>>>) {
    let barrier = barrier_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(b) = barrier {
        b.arrive_and_wait().await;
    }
}

/// Test-only seam that parks the supervisor immediately before the graceful
/// Close frame send in [`cleanup_download`]. Lets a test reset the peer
/// transport so the Close send deterministically fails after a successful
/// transfer. The seam is a no-op when no barrier is installed.
#[cfg(test)]
static TEST_PRE_CLOSE_SEND_BARRIER: LazyLock<Mutex<Option<Arc<LifecycleBarrier>>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
pub(crate) fn set_pre_close_send_barrier_for_test(barrier: Option<Arc<LifecycleBarrier>>) {
    set_barrier_for_test(&TEST_PRE_CLOSE_SEND_BARRIER, barrier);
}

/// Test-only seam that parks the supervisor immediately before the
/// `FILE_DOWNLOAD_DETAILS` send. Lets a test reset the peer transport so the
/// details send deterministically fails, exercising the pre-transfer
/// `"details send failed"` primary-error branch. The seam is a no-op when no
/// barrier is installed.
#[cfg(test)]
static TEST_PRE_DETAILS_SEND_BARRIER: LazyLock<Mutex<Option<Arc<LifecycleBarrier>>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
pub(crate) fn set_pre_details_send_barrier_for_test(barrier: Option<Arc<LifecycleBarrier>>) {
    set_barrier_for_test(&TEST_PRE_DETAILS_SEND_BARRIER, barrier);
}

/// Test-only seam that parks the supervisor immediately before a file chunk
/// send in [`run_sending_phase`]. Lets a test reset the peer transport so the
/// chunk send deterministically fails, exercising the mid-transfer
/// `"chunk send failed"` primary-error branch. The seam is a no-op when no
/// barrier is installed.
#[cfg(test)]
static TEST_PRE_CHUNK_SEND_BARRIER: LazyLock<Mutex<Option<Arc<LifecycleBarrier>>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
pub(crate) fn set_pre_chunk_send_barrier_for_test(barrier: Option<Arc<LifecycleBarrier>>) {
    set_barrier_for_test(&TEST_PRE_CHUNK_SEND_BARRIER, barrier);
}

/// Test-only seam that shrinks the file-transfer socket's send buffer to the
/// given byte count after connect. A small send buffer makes a file-chunk
/// send block (its write fills the socket) so a peer terminal event can
/// deterministically win the send select's incoming arm in
/// `run_sending_phase`. The seam is a no-op when `None`.
#[cfg(test)]
static TEST_FILE_WS_SNDBUF: Mutex<Option<usize>> = Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_file_ws_sndbuf_for_test(bytes: Option<usize>) {
    *TEST_FILE_WS_SNDBUF
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = bytes;
}

/// Test-only seam that exposes the supervisor's authoritative transfer result
/// to integration tests. The supervisor sends the selected `TransferOutcome`
/// at the start of unified cleanup — covering both transfer-loop results and
/// pre-transfer primary errors — to the current observer. The seam is a no-op
/// when no observer is installed; production behaviour is therefore unchanged.
#[cfg(test)]
static TEST_TRANSFER_OUTCOME_OBSERVER: LazyLock<
    Mutex<Option<mpsc::UnboundedSender<TransferOutcome>>>,
> = LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
pub(crate) fn set_transfer_outcome_observer_for_test(
    observer: Option<mpsc::UnboundedSender<TransferOutcome>>,
) {
    let mut guard = TEST_TRANSFER_OUTCOME_OBSERVER
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *guard = observer;
}

#[cfg(test)]
fn notify_transfer_outcome_observer(authoritative: &AuthoritativeResult) {
    let observer = TEST_TRANSFER_OUTCOME_OBSERVER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(tx) = observer {
        let _ = tx.send(authoritative.clone().into_outcome());
    }
}

/// Test-only seam that exposes cleanup failures (Close-send failure or
/// graceful-shutdown timeout) to integration tests. Lets a test assert that a
/// cleanup failure was recorded without masking the preserved primary result.
/// The seam is a no-op when no observer is installed.
#[cfg(test)]
static TEST_CLEANUP_FAILURE_OBSERVER: LazyLock<Mutex<Option<mpsc::UnboundedSender<String>>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
pub(crate) fn set_cleanup_failure_observer_for_test(
    observer: Option<mpsc::UnboundedSender<String>>,
) {
    let mut guard = TEST_CLEANUP_FAILURE_OBSERVER
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *guard = observer;
}

#[cfg(test)]
fn notify_cleanup_failure(message: String) {
    let observer = TEST_CLEANUP_FAILURE_OBSERVER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(tx) = observer {
        let _ = tx.send(message);
    }
}

/// Test-only seam that forces the chunk `write_all` in
/// [`handle_file_upload_internal`] to fail, exercising the
/// `"Failed to write chunk to file"` error branch and its partial-file
/// cleanup. The seam is a no-op in production.
#[cfg(test)]
static TEST_FORCE_UPLOAD_WRITE_FAILURE: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

#[cfg(test)]
pub(crate) fn set_force_upload_write_failure_for_test(force: bool) {
    let mut guard = TEST_FORCE_UPLOAD_WRITE_FAILURE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *guard = force;
}

#[cfg(test)]
fn force_upload_write_failure() -> bool {
    let guard = TEST_FORCE_UPLOAD_WRITE_FAILURE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *guard
}

#[cfg(not(test))]
fn force_upload_write_failure() -> bool {
    false
}

type WsSender = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    WsMessage,
>;
type WsReceiver = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

/// Authoritative transfer result selected by the supervisor before unified
/// cleanup. Once a primary operation failure has been selected, later peer
/// terminal events and cleanup failures cannot replace it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthoritativeResult {
    /// No result yet — used internally before the clean-EOF boundary.
    Pending,
    /// A post-connect primary operation failed: `SERVER_READY` validation,
    /// job lookup, bundle-directory resolution, canonicalisation, path
    /// containment, metadata inspection, file open, details send, file read,
    /// or chunk send.
    PrimaryError(String),
    /// Peer sent Close, EOF, or a receive error before the clean-EOF boundary.
    PeerTerminal(String),
    /// Clean EOF after every byte was sent successfully and expected-size
    /// equality held.
    CleanEof,
}

impl AuthoritativeResult {
    fn into_outcome(self) -> TransferOutcome {
        match self {
            Self::Pending => TransferOutcome::PeerTerminal("exited without result".to_string()),
            Self::PrimaryError(msg) => TransferOutcome::PrimaryError(msg),
            Self::PeerTerminal(msg) => TransferOutcome::PeerTerminal(msg),
            Self::CleanEof => TransferOutcome::CleanEof,
        }
    }
}

/// Same as [`AuthoritativeResult`] but exposes the terminal variants only;
/// used after the supervisor finishes to drive completion and failure
/// reporting without exposing internal `Pending` state. `pub(crate)` so the
/// test-only outcome observer can hand it to integration tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TransferOutcome {
    PrimaryError(String),
    PeerTerminal(String),
    CleanEof,
}

enum ChunkState {
    Reading,
    Sending,
}

enum IncomingEvent {
    Pause,
    Resume,
    Close,
    Eof,
    Error(String),
    Ignored,
}

enum LoopStep {
    Continue,
    SetState(ChunkState),
    Finish(AuthoritativeResult),
}

static FILE_LIST_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(FILE_LIST_CONCURRENCY_LIMIT)));

#[cfg(test)]
pub(crate) fn close_file_list_semaphore_for_test() {
    FILE_LIST_SEMAPHORE.close();
}

/// Client-facing error from a working-directory lookup.
enum JobLookupError {
    NotSubmitted,
    NotFound,
    Database(String),
}

impl JobLookupError {
    /// The exact error string sent to the client over the wire.
    fn client_message(&self) -> String {
        match self {
            Self::NotSubmitted => "Job is not submitted".to_string(),
            Self::NotFound => "Job does not exist".to_string(),
            Self::Database(e) => format!("Database error: {e}"),
        }
    }
}

/// Looks up a job's working directory in the database, returning the exact
/// client-facing error message when the lookup fails.
async fn lookup_job_working_directory(job_id: i64) -> Result<String, JobLookupError> {
    match db::get_job_by_job_id(job_id).await {
        Ok(Some(job)) => {
            if job.submitting {
                Err(JobLookupError::NotSubmitted)
            } else {
                Ok(job.working_directory)
            }
        }
        Ok(None) => Err(JobLookupError::NotFound),
        Err(e) => Err(JobLookupError::Database(e)),
    }
}

/// Resolve a job's working directory: from the database when `job_id != 0`,
/// otherwise from the bundle manager. Returns the client-facing error when the
/// database lookup fails.
async fn resolve_working_directory_for_job(
    job_id: i64,
    bundle_hash: &str,
    details: Value,
    job_data: &str,
    context: &str,
) -> Result<String, JobLookupError> {
    if job_id != 0 {
        lookup_job_working_directory(job_id).await
    } else {
        Ok(resolve_working_directory(bundle_hash, details, job_data, context).await)
    }
}

/// Caps a file-listing length to the wire's `u32` count field, mirroring
/// `cap_scheduler_id` / `capped_status_from_json` in `jobs/mod.rs`. When the
/// listing exceeds `u32::MAX` entries the count saturates and the excess is
/// dropped; callers should surface that truncation.
fn cap_file_count(len: usize) -> u32 {
    let capped = u32::try_from(len).unwrap_or(u32::MAX);
    if len > u32::MAX as usize {
        warn!(
            "handle_file_list: file listing truncated to {} entries ({} present)",
            capped, len
        );
    }
    capped
}

/// Caller note: this function spawns internally and does not need to be awaited.
pub fn handle_file_list(mut msg: Message) {
    let sem = FILE_LIST_SEMAPHORE.clone();
    tokio::spawn(async move {
        debug!("handle_file_list: received request");
        let _permit = match sem.acquire_owned().await {
            Ok(permit) => permit,
            Err(e) => {
                error!(
                    "handle_file_list: semaphore closed, dropping request: {}",
                    e
                );
                return;
            }
        };
        let job_id = i64::from(msg.pop_uint());
        let uuid = msg.pop_string();
        let bundle_hash = msg.pop_string();
        let dir_path = msg.pop_string();
        let is_recursive = msg.pop_bool();
        debug!(
            "handle_file_list: job_id={}, uuid={}, bundle_hash={}, dir_path={}, recursive={}",
            job_id, uuid, bundle_hash, dir_path, is_recursive
        );

        let working_directory = match resolve_working_directory_for_job(
            job_id,
            &bundle_hash,
            json!(dir_path.clone()),
            "file_list",
            "handle_file_list",
        )
        .await
        {
            Ok(working_directory) => working_directory,
            Err(err) => {
                log_job_lookup_error("handle_file_list", job_id, &err);
                send_file_list_error(&uuid, &err.client_message());
                return;
            }
        };

        let working_directory = match fs::canonicalize(&working_directory).await {
            Ok(path) => path.to_string_lossy().into_owned(),
            Err(e) => {
                warn!(
                    "handle_file_list: Failed to canonicalize working directory: {}",
                    e
                );
                send_file_list_error(&uuid, "Path to list files does not exist");
                return;
            }
        };

        let full_path = Path::new(&working_directory).join(dir_path.trim_start_matches('/'));
        let abs_path = match fs::canonicalize(&full_path).await {
            Ok(path) => path,
            Err(e) => {
                warn!("handle_file_list: Failed to canonicalize path: {}", e);
                send_file_list_error(&uuid, "Path to list files does not exist");
                return;
            }
        };

        if !validate_path_is_within(&abs_path, &working_directory).await {
            send_file_list_error(&uuid, "Path to list files is outside the working directory");
            return;
        }

        if validate_list_target_is_directory(&abs_path).await.is_err() {
            send_file_list_error(&uuid, "Path to list files is not a directory");
            return;
        }

        let mut file_list = Vec::new();
        if is_recursive {
            let mut stack = vec![abs_path.clone()];
            while let Some(current_dir) = stack.pop() {
                let mut handler = RecursiveFileListHandler {
                    file_list: &mut file_list,
                    stack: &mut stack,
                    working_directory: &working_directory,
                };
                read_dir_into(&current_dir, &mut handler).await;
            }
        } else {
            let mut handler = FileListHandler {
                file_list: &mut file_list,
                working_directory: &working_directory,
            };
            read_dir_into(&abs_path, &mut handler).await;
        }

        let mut result = Message::new(FILE_LIST, Priority::Highest, &uuid);
        result.push_string(&uuid);
        let file_count = cap_file_count(file_list.len());
        result.push_uint(file_count);
        debug!(
            "handle_file_list: sending FILE_LIST response with {} files",
            file_count
        );
        for (path, is_dir, size) in file_list.into_iter().take(file_count as usize) {
            result.push_string(&path);
            result.push_bool(is_dir);
            result.push_ulong(size);
        }
        let data_len = result.get_data().len();
        debug!(
            "handle_file_list: queuing FILE_LIST message ({} bytes)",
            data_len
        );
        get_websocket_client().queue_message(uuid, result.get_data().clone(), Priority::Highest);
        debug!("handle_file_list: FILE_LIST message queued");
    });
}

async fn validate_list_target_is_directory(abs_path: &Path) -> Result<(), ()> {
    match fs::metadata(abs_path).await {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(()),
        Err(e) => {
            warn!("handle_file_list: Failed to get file metadata: {}", e);
            Err(())
        }
    }
}

async fn collect_dir_entry(
    entry: fs::DirEntry,
    working_directory: &str,
) -> Option<(String, bool, u64)> {
    let path = entry.path();
    let metadata = match entry.metadata().await {
        Ok(metadata) => metadata,
        Err(e) => {
            warn!(
                "collect_dir_entry: failed to read metadata for {:?}: {}",
                path, e
            );
            return None;
        }
    };
    if metadata.is_symlink() {
        return None;
    }

    let relative_path = path
        .strip_prefix(working_directory)
        .unwrap_or(&path)
        .to_string_lossy()
        .into_owned();
    let is_dir = metadata.is_dir();
    let size = if is_dir { 0 } else { metadata.len() };
    Some((relative_path, is_dir, size))
}

/// A source of directory entries whose iteration can fail mid-stream.
trait DirEntrySource {
    async fn next_entry(&mut self) -> std::io::Result<Option<fs::DirEntry>>;
}

impl DirEntrySource for fs::ReadDir {
    async fn next_entry(&mut self) -> std::io::Result<Option<fs::DirEntry>> {
        fs::ReadDir::next_entry(self).await
    }
}

/// Handles a single directory entry during iteration.
trait DirEntryHandler {
    async fn handle(&mut self, entry: fs::DirEntry);
}

/// Read a directory and feed each entry to `handler`. Logs a warning and
/// skips the directory if `read_dir` fails.
async fn read_dir_into<H: DirEntryHandler>(dir: &Path, handler: &mut H) {
    match fs::read_dir(dir).await {
        Ok(mut entries) => {
            for_each_dir_entry(&mut entries, dir, handler).await;
        }
        Err(e) => {
            warn!(
                "handle_file_list: failed to read directory {:?}: {}",
                dir, e
            );
        }
    }
}

/// Iterate a directory stream, invoking `handler` for each entry. Logs a warning
/// and stops iteration if `next_entry` fails.
async fn for_each_dir_entry<S, H>(entries: &mut S, dir: &Path, handler: &mut H)
where
    S: DirEntrySource,
    H: DirEntryHandler,
{
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => handler.handle(entry).await,
            Ok(None) => break,
            Err(e) => {
                warn!(
                    "handle_file_list: failed to read directory entry in {:?}: {}",
                    dir, e
                );
                break;
            }
        }
    }
}

/// Collects entries from a single directory into `file_list`, pushing
/// subdirectories onto `stack` for recursive traversal.
struct RecursiveFileListHandler<'a> {
    file_list: &'a mut Vec<(String, bool, u64)>,
    stack: &'a mut Vec<PathBuf>,
    working_directory: &'a str,
}

impl DirEntryHandler for RecursiveFileListHandler<'_> {
    async fn handle(&mut self, entry: fs::DirEntry) {
        let path = entry.path();
        if let Some((relative_path, is_dir, size)) =
            collect_dir_entry(entry, self.working_directory).await
        {
            self.file_list.push((relative_path, is_dir, size));
            if is_dir {
                self.stack.push(path);
            }
        }
    }
}

/// Collects entries from a single directory into `file_list`.
struct FileListHandler<'a> {
    file_list: &'a mut Vec<(String, bool, u64)>,
    working_directory: &'a str,
}

impl DirEntryHandler for FileListHandler<'_> {
    async fn handle(&mut self, entry: fs::DirEntry) {
        if let Some(entry_info) = collect_dir_entry(entry, self.working_directory).await {
            self.file_list.push(entry_info);
        }
    }
}

fn send_file_list_error(uuid: &str, error_msg: &str) {
    let mut result = Message::new(FILE_LIST_ERROR, Priority::Highest, uuid);
    result.push_string(uuid);
    result.push_string(error_msg);
    get_websocket_client().queue_message(
        uuid.to_string(),
        result.get_data().clone(),
        Priority::Highest,
    );
}

pub fn handle_file_download(mut msg: Message) {
    let job_id = i64::from(msg.pop_uint());
    let uuid = msg.pop_string();
    let bundle_hash = msg.pop_string();
    let file_path = msg.pop_string();

    // Read config BEFORE spawning to capture the correct URL for this download
    let ws_endpoint = crate::config::get_websocket_endpoint();

    tokio::spawn(async move {
        run_download_supervisor(job_id, uuid, bundle_hash, file_path, ws_endpoint).await;
    });
}

/// One supervisor task owns both WebSocket halves and all download lifecycle
/// state from immediately after `connect_async` until resource release. There
/// is no detached pause/resume listener. The supervisor drives Connected,
/// Transferring, Closing, and Forced release control flow.
async fn run_download_supervisor(
    job_id: i64,
    uuid: String,
    bundle_hash: String,
    file_path: String,
    ws_endpoint: String,
) {
    debug!(
        "handle_file_download: STARTED - job_id={}, uuid={}, bundle_hash={}, file_path={}",
        job_id, uuid, bundle_hash, file_path
    );

    // --- Connected: establish the WebSocket and own both halves immediately.
    let Some((mut ws_sender, mut ws_receiver)) = connect_file_ws_raw(
        &ws_endpoint,
        &uuid,
        "handle_file_download: ",
        "file download",
    )
    .await
    else {
        queue_file_error_on_main_ws(
            &uuid,
            "Failed to connect to file websocket",
            FILE_DOWNLOAD_ERROR,
        );
        return;
    };

    // --- Connected → readiness validation.
    if let Err(reason) = validate_server_ready(&mut ws_receiver).await {
        warn!("handle_file_download: SERVER_READY validation failed ({reason}); entering cleanup");
        return fail_download(
            &mut ws_sender,
            &mut ws_receiver,
            &uuid,
            Some(&format!("SERVER_READY validation failed: {reason}")),
            format!("SERVER_READY validation failed: {reason}"),
        )
        .await;
    }

    // --- Connected → post-connect primary operations (each may select a primary error).
    debug!(
        "handle_file_download: SERVER_READY received, resolving working directory for job_id={}",
        job_id
    );
    let working_directory = match resolve_working_directory_for_job(
        job_id,
        &bundle_hash,
        json!(file_path.clone()),
        "file_download",
        "handle_file_download",
    )
    .await
    {
        Ok(working_directory) => working_directory,
        Err(err) => {
            log_job_lookup_error("handle_file_download", job_id, &err);
            return fail_download(
                &mut ws_sender,
                &mut ws_receiver,
                &uuid,
                Some(&err.client_message()),
                format!("job lookup failed: {}", err.client_message()),
            )
            .await;
        }
    };

    debug!(
        "handle_file_download: working_directory={}, file_path={}",
        working_directory, file_path
    );
    let trimmed_path = file_path.trim_start_matches('/').to_string();
    let full_path = Path::new(&working_directory).join(&trimmed_path);
    debug!("handle_file_download: full_path={:?}", full_path);
    let abs_path = match fs::canonicalize(&full_path).await {
        Ok(path) => {
            debug!("handle_file_download: canonicalized path={:?}", path);
            path
        }
        Err(e) => {
            warn!("handle_file_download: Failed to canonicalize path: {}", e);
            return fail_download(
                &mut ws_sender,
                &mut ws_receiver,
                &uuid,
                Some("Path to file download does not exist"),
                "canonicalize failed".to_string(),
            )
            .await;
        }
    };

    if !validate_path_is_within(&abs_path, &working_directory).await {
        warn!("handle_file_download: Path validation failed - outside working directory");
        return fail_download(
            &mut ws_sender,
            &mut ws_receiver,
            &uuid,
            Some("Path to file download is outside the working directory"),
            "path outside working directory".to_string(),
        )
        .await;
    }

    debug!("handle_file_download: Getting file metadata");
    let file_meta = match fs::metadata(&abs_path).await {
        Ok(m) if m.is_file() => {
            debug!("handle_file_download: File found, size={} bytes", m.len());
            m
        }
        Ok(m) => {
            warn!(
                "handle_file_download: Path is not a file (is_directory={})",
                m.is_dir()
            );
            return fail_download(
                &mut ws_sender,
                &mut ws_receiver,
                &uuid,
                Some("Path to file download is not a file"),
                "path is not a file".to_string(),
            )
            .await;
        }
        Err(e) => {
            warn!("handle_file_download: Failed to get file metadata: {}", e);
            return fail_download(
                &mut ws_sender,
                &mut ws_receiver,
                &uuid,
                Some(&format!("Failed to get file metadata: {e}")),
                "metadata read failed".to_string(),
            )
            .await;
        }
    };

    let file_size = file_meta.len();
    debug!(
        "handle_file_download: Sending FILE_DOWNLOAD_DETAILS (file_size={} bytes)",
        file_size
    );
    let mut details_msg = Message::new(FILE_DOWNLOAD_DETAILS, Priority::Highest, &uuid);
    details_msg.push_ulong(file_size);
    // Test seam: park before the DETAILS send so a test can reset the peer
    // transport and make the details send deterministically fail. No-op when
    // no barrier is installed.
    #[cfg(test)]
    arrive_barrier(&TEST_PRE_DETAILS_SEND_BARRIER).await;
    if let Err(e) = ws_sender
        .send(WsMessage::Binary(details_msg.get_data().clone().into()))
        .await
    {
        warn!(
            "handle_file_download: Failed to send FILE_DOWNLOAD_DETAILS: {}",
            e
        );
        return fail_download(
            &mut ws_sender,
            &mut ws_receiver,
            &uuid,
            None,
            "details send failed".to_string(),
        )
        .await;
    }
    debug!("handle_file_download: FILE_DOWNLOAD_DETAILS sent successfully");

    debug!("handle_file_download: Opening file for reading");
    let mut file = match File::open(&abs_path).await {
        Ok(f) => {
            debug!("handle_file_download: File opened successfully");
            f
        }
        Err(e) => {
            warn!("Failed to open file for download: {}", e);
            return fail_download(
                &mut ws_sender,
                &mut ws_receiver,
                &uuid,
                Some("Failed to open file for download"),
                "file open failed".to_string(),
            )
            .await;
        }
    };

    // --- Transferring: one ordered supervisor event loop drives file reads,
    // chunk sends, pause/resume input, and peer terminal events.
    let is_paused = Arc::new(AtomicBool::new(false));
    let resume_notify = Arc::new(Notify::new());
    let download_start = std::time::Instant::now();
    let mut buffer = vec![0u8; DOWNLOAD_CHUNK_SIZE];

    let mut ctx = TransferContext {
        ws_sender: &mut ws_sender,
        ws_receiver: &mut ws_receiver,
        file: &mut file,
        buffer: &mut buffer,
        is_paused: &is_paused,
        resume_notify: &resume_notify,
        uuid: &uuid,
    };
    let state = run_transfer_loop(&mut ctx, file_size).await;

    // --- User-facing reporting from the authoritative result (cleanup below
    // never replaces this).
    match state.authoritative().clone().into_outcome() {
        TransferOutcome::CleanEof => {
            debug!(
                "handle_file_download: COMPLETED - downloaded {} bytes in {:?}",
                state.total_bytes(),
                download_start.elapsed()
            );
        }
        TransferOutcome::PrimaryError(msg) => {
            warn!("handle_file_download: primary transfer failure: {}", msg);
        }
        TransferOutcome::PeerTerminal(msg) => {
            warn!(
                "handle_file_download: peer terminal event during transfer: {}",
                msg
            );
        }
    }

    // --- Closing → Forced release unified cleanup. The supervisor still owns
    // both halves here; they are dropped as the task ends.
    cleanup_download(&mut ws_sender, &mut ws_receiver, state.take_authoritative()).await;
}

/// Validate `SERVER_READY` on the supervisor-owned receive half. Returns the
/// `SERVER_READY` message on success, or the reason string on any readiness
/// failure shape (invalid ID, non-binary, receive error, peer EOF, timeout).
async fn validate_server_ready(ws_receiver: &mut WsReceiver) -> Result<Message, String> {
    let timeout = server_ready_timeout();
    let handshake = tokio::time::timeout(timeout, ws_receiver.next()).await;
    match handshake {
        Ok(Some(Ok(WsMessage::Binary(data)))) => {
            let msg = Message::from_data(data.to_vec());
            if msg.id == SERVER_READY {
                Ok(msg)
            } else {
                Err(format!("expected SERVER_READY, got {}", msg.id))
            }
        }
        Ok(Some(Ok(_))) => Err("expected binary SERVER_READY, got unexpected frame".to_string()),
        Ok(Some(Err(e))) => Err(format!("handshake error: {e}")),
        Ok(None) => Err("server closed connection before sending SERVER_READY".to_string()),
        Err(_) => Err(format!(
            "timeout waiting for SERVER_READY after {}s",
            server_ready_timeout().as_secs()
        )),
    }
}

struct TransferContext<'a> {
    ws_sender: &'a mut WsSender,
    ws_receiver: &'a mut WsReceiver,
    file: &'a mut File,
    buffer: &'a mut [u8],
    is_paused: &'a Arc<AtomicBool>,
    resume_notify: &'a Arc<Notify>,
    uuid: &'a str,
}

/// Drive file reads, chunk sends, pause/resume input, and peer terminal
/// events in one ordered event loop. Transmitted bytes advance only after a
/// chunk send resolves successfully. `COMPLETED` requires clean EOF plus
/// expected-size equality. Once a primary error is selected, later peer
/// terminal events cannot replace it.
async fn run_transfer_loop(ctx: &mut TransferContext<'_>, file_size: u64) -> TransferState {
    let mut state = TransferState::new(file_size);
    let mut chunk_state = ChunkState::Reading;

    loop {
        let step = match chunk_state {
            ChunkState::Reading => run_reading_phase(ctx, &mut state).await,
            ChunkState::Sending => {
                run_sending_phase(
                    ctx.ws_sender,
                    ctx.ws_receiver,
                    ctx.is_paused,
                    ctx.resume_notify,
                    &mut state,
                )
                .await
            }
        };

        match step {
            LoopStep::Continue => {}
            LoopStep::SetState(next) => chunk_state = next,
            LoopStep::Finish(result) => {
                state.set_authoritative(result);
                break;
            }
        }
    }

    state
}

async fn run_reading_phase(ctx: &mut TransferContext<'_>, state: &mut TransferState) -> LoopStep {
    // Process any Pause/Resume/terminal messages already buffered before
    // arming a file read, so a Pause that arrived during the previous send is
    // honoured promptly.
    if let Some(step) =
        drain_pending_incoming(ctx.ws_receiver, ctx.is_paused, ctx.resume_notify, state)
    {
        return step;
    }

    if ctx.is_paused.load(Ordering::Acquire) {
        // While paused we do not arm a file read; we just wait for resume or a
        // peer terminal event.
        return wait_for_terminal_or_resume(
            ctx.ws_receiver,
            ctx.is_paused,
            ctx.resume_notify,
            state,
        )
        .await;
    }

    let mut read_fut = Box::pin(ctx.file.read(ctx.buffer));
    tokio::select! {
        biased;
        incoming = ctx.ws_receiver.next() => {
            handle_incoming_event(incoming, ctx.is_paused, ctx.resume_notify, state)
        }
        read_result = &mut read_fut => {
            match read_result {
                Ok(0) => {
                    // Clean EOF is only valid after every byte has been sent
                    // successfully and total bytes match the expected size.
                    trace!("handle_file_download: End of file reached");
                    // Test seam: arrive-and-wait on the zero-byte-EOF barrier
                    // before consulting authoritative state and polling for
                    // peer terminal events. The seam is a no-op when no
                    // barrier is installed.
                    #[cfg(test)]
                    arrive_barrier(&TEST_ZERO_BYTE_EOF_BARRIER).await;
                    let expected = state.expected_size();
                    let transmitted = state.total_bytes();
                    if transmitted == expected && !state.authoritative().is_primary() {
                        // One zero-duration poll for a peer terminal event
                        // that may already be ready in the WebSocket receive
                        // buffer. Per the approved design, a terminal event
                        // that becomes ready in this poll wins over the
                        // clean-EOF boundary. Events that are still pending
                        // belong to cleanup, not transfer-result selection.
                        use futures_util::FutureExt;
                        match ctx.ws_receiver.next().now_or_never() {
                            Some(Some(Ok(WsMessage::Close(_)))) => LoopStep::Finish(
                                state.peer_terminal("peer Close".to_string()),
                            ),
                            Some(Some(Err(_)) | None) => {
                                LoopStep::Finish(state.peer_terminal("peer EOF".to_string()))
                            }
                            // A control frame arriving at the boundary is
                            // not a transfer failure; commit CleanEof.
                            Some(Some(Ok(_))) | None => {
                                LoopStep::Finish(AuthoritativeResult::CleanEof)
                            }
                        }
                    } else {
                        // Size mismatch (file truncated or modified during the
                        // transfer): report it over the wire as the existing
                        // protocol does, then select the primary error.
                        warn!(
                            "handle_file_download: File size mismatch: expected {expected} bytes, got {transmitted} bytes (file truncated or modified during download)"
                        );
                        send_file_error(
                            ctx.ws_sender,
                            ctx.uuid,
                            &format!("File size mismatch: expected {expected}, got {transmitted}"),
                            FILE_DOWNLOAD_ERROR,
                        )
                        .await;
                        LoopStep::Finish(AuthoritativeResult::PrimaryError(format!(
                            "unexpected EOF: transmitted {transmitted} of {expected} bytes"
                        )))
                    }
                }
                Ok(n) => {
                    trace!("handle_file_download: Read {} bytes from file", n);
                    // Build the chunk message bytes and arm the Sending phase.
                    let mut chunk_msg = Message::new(FILE_CHUNK, Priority::Highest, ctx.uuid);
                    chunk_msg.push_bytes(&ctx.buffer[..n]);
                    let bytes: Bytes = chunk_msg.get_data().clone().into();
                    state.pending_chunk_bytes = Some(bytes);
                    state.pending_chunk_len = n;
                    LoopStep::SetState(ChunkState::Sending)
                }
                Err(e) => {
                    warn!("Error reading file: {}", e);
                    send_file_error(
                        ctx.ws_sender,
                        ctx.uuid,
                        "Exception reading file",
                        FILE_DOWNLOAD_ERROR,
                    )
                    .await;
                    LoopStep::Finish(state.primary("file read failed"))
                }
            }
        }
    }
}

async fn run_sending_phase(
    ws_sender: &mut WsSender,
    ws_receiver: &mut WsReceiver,
    is_paused: &Arc<AtomicBool>,
    resume_notify: &Arc<Notify>,
    state: &mut TransferState,
) -> LoopStep {
    // Process any Pause/Resume/terminal messages already buffered (e.g. a
    // Pause that arrived while the previous chunk send was in flight) before
    // sending, so flow control is honoured promptly even on a fast socket.
    if let Some(step) = drain_pending_incoming(ws_receiver, is_paused, resume_notify, state) {
        return step;
    }

    // Honour pause before sending: if a Pause arrived while a chunk was
    // pending, the previous Sending iteration restored the chunk and set the
    // pause flag, but `LoopStep::Continue` kept the state as Sending. Without
    // this guard the restored chunk would be retried immediately while still
    // paused, breaking the flow-control protocol. While paused we wait for
    // Resume (or a peer terminal event) and keep the pending chunk in state so
    // the next Sending iteration transmits it.
    if is_paused.load(Ordering::Acquire) {
        return wait_for_terminal_or_resume(ws_receiver, is_paused, resume_notify, state).await;
    }

    // Take the pending chunk bytes out for the duration of this phase; if a
    // peer input branch wins the select, we restore the original bytes so
    // the chunk can be retried on the next Sending iteration.
    // Invariant: a pending chunk is always present when the Sending phase
    // runs — it is set only by run_reading_phase immediately before
    // transitioning to Sending, and cleared only by this phase's send-success
    // branch which transitions back to Reading.
    let pending_bytes = state
        .pending_chunk_bytes
        .take()
        .expect("pending chunk present when Sending phase runs");
    let chunk_len = state.pending_chunk_len;
    // Test seam: arrive-and-wait on the pre-chunk-send barrier if installed,
    // so a test can reset the peer transport before the chunk send. The seam
    // is a no-op when no barrier is set.
    #[cfg(test)]
    arrive_barrier(&TEST_PRE_CHUNK_SEND_BARRIER).await;
    let ws_msg = WsMessage::Binary(pending_bytes.clone());
    let mut send_fut = Box::pin(ws_sender.send(ws_msg));

    tokio::select! {
        biased;
        send_result = &mut send_fut => {
            state.pending_chunk_bytes = None;
            state.pending_chunk_len = 0;
            match send_result {
                Ok(()) => {
                    trace!("handle_file_download: Chunk sent successfully");
                    // Accounting happens ONLY after a successful send.
                    state.transmitted_bytes += chunk_len as u64;
                    let is_final = state.transmitted_bytes == state.expected_size;
                    // Yield after non-final chunks so a Pause that is still in
                    // transit can be delivered and processed by the next phase's
                    // drain. Without this the supervisor can stream the whole
                    // file back-to-back on a fast socket and finish before the
                    // peer's Pause ever arrives, defeating the flow-control
                    // protocol. The final chunk does not yield so barrier-based
                    // race tests observe the send-complete boundary
                    // deterministically.
                    if !is_final {
                        tokio::task::yield_now().await;
                    }
                    // Test seam: arrive-and-wait on the final-send barrier if
                    // this was the last chunk and a barrier is installed. The
                    // seam is a no-op when no barrier is set.
                    #[cfg(test)]
                    if is_final {
                        arrive_barrier(&TEST_FINAL_SEND_BARRIER).await;
                    }
                    LoopStep::SetState(ChunkState::Reading)
                }
                Err(e) => {
                    warn!("handle_file_download: Failed to send chunk: {}", e);
                    LoopStep::Finish(state.primary("chunk send failed"))
                }
            }
        }
        incoming = ws_receiver.next() => {
            // Restore the chunk so the next Sending phase can retry.
            state.pending_chunk_bytes = Some(pending_bytes);
            handle_incoming_event(incoming, is_paused, resume_notify, state)
        }
    }
}

async fn wait_for_terminal_or_resume(
    ws_receiver: &mut WsReceiver,
    is_paused: &Arc<AtomicBool>,
    resume_notify: &Arc<Notify>,
    state: &mut TransferState,
) -> LoopStep {
    tokio::select! {
        biased;
        incoming = ws_receiver.next() => {
            handle_incoming_event(incoming, is_paused, resume_notify, state)
        },
        () = resume_notify.notified(), if is_paused.load(Ordering::Acquire) => {
            is_paused.store(false, Ordering::Release);
            LoopStep::Continue
        }
    }
}

fn classify_incoming(
    incoming: Option<Result<WsMessage, tokio_tungstenite::tungstenite::Error>>,
) -> IncomingEvent {
    match incoming {
        None => IncomingEvent::Eof,
        Some(Ok(WsMessage::Close(_))) => IncomingEvent::Close,
        Some(Ok(WsMessage::Binary(data))) => {
            let msg = Message::from_data(data.to_vec());
            if msg.id == PAUSE_FILE_CHUNK_STREAM {
                IncomingEvent::Pause
            } else if msg.id == RESUME_FILE_CHUNK_STREAM {
                IncomingEvent::Resume
            } else {
                IncomingEvent::Ignored
            }
        }
        Some(Ok(_)) => IncomingEvent::Ignored,
        Some(Err(e)) => IncomingEvent::Error(e.to_string()),
    }
}

/// Apply a single incoming WebSocket event to the transfer state, updating the
/// pause flag and resume notification, and returning the `LoopStep` the
/// transfer loop should take. Peer Close/EOF/error events become the
/// authoritative terminal result.
fn handle_incoming_event(
    incoming: Option<Result<WsMessage, tokio_tungstenite::tungstenite::Error>>,
    is_paused: &Arc<AtomicBool>,
    resume_notify: &Arc<Notify>,
    state: &mut TransferState,
) -> LoopStep {
    use futures_util::FutureExt;
    match classify_incoming(incoming) {
        IncomingEvent::Pause => {
            is_paused.store(true, Ordering::Release);
            let _ = Box::pin(resume_notify.notified()).now_or_never();
            LoopStep::Continue
        }
        IncomingEvent::Resume => {
            is_paused.store(false, Ordering::Release);
            resume_notify.notify_one();
            LoopStep::Continue
        }
        IncomingEvent::Close => LoopStep::Finish(state.peer_terminal("peer Close".to_string())),
        IncomingEvent::Eof => LoopStep::Finish(state.peer_terminal("peer EOF".to_string())),
        IncomingEvent::Error(msg) => {
            LoopStep::Finish(state.peer_terminal(format!("peer receive error: {msg}")))
        }
        IncomingEvent::Ignored => LoopStep::Continue,
    }
}

/// Drain any incoming WebSocket messages that are already buffered without
/// blocking, applying Pause/Resume state and returning a terminal `LoopStep`
/// if a peer Close, EOF, or receive error is pending. This is called between
/// transfer phases so a Pause that arrives while a chunk send is in flight is
/// honoured promptly instead of being deferred until the transfer reaches EOF
/// on a fast socket. Returns `None` when no message is immediately ready.
fn drain_pending_incoming<S>(
    ws_receiver: &mut S,
    is_paused: &Arc<AtomicBool>,
    resume_notify: &Arc<Notify>,
    state: &mut TransferState,
) -> Option<LoopStep>
where
    S: futures_util::Stream<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    use futures_util::FutureExt;
    loop {
        match ws_receiver.next().now_or_never() {
            Some(incoming) => {
                let step = handle_incoming_event(incoming, is_paused, resume_notify, state);
                if !matches!(step, LoopStep::Continue) {
                    return Some(step);
                }
            }
            None => return None,
        }
    }
}

/// Unified cleanup epilogue. Sends a standard WebSocket Close frame, keeps the
/// receive half active for peer acknowledgement, and bounds the entire
/// graceful shutdown by one total `graceful_close_timeout()` deadline. On
/// graceful failure or timeout the supervisor drops both halves as the task
/// ends — there is no child listener to abort or await.
async fn cleanup_download(
    ws_sender: &mut WsSender,
    ws_receiver: &mut WsReceiver,
    primary: AuthoritativeResult,
) {
    // Test seam: expose the authoritative result (transfer-loop or pre-transfer
    // primary error) to integration tests before cleanup consumes it. No-op
    // when no observer is installed.
    #[cfg(test)]
    notify_transfer_outcome_observer(&primary);

    // Test seam: park before the Close send so a test can reset the peer
    // transport and make the Close send deterministically fail after a
    // successful transfer. No-op when no barrier is installed.
    #[cfg(test)]
    arrive_barrier(&TEST_PRE_CLOSE_SEND_BARRIER).await;

    // Preserve the primary transfer result — cleanup errors cannot replace it.
    let primary_error = match primary {
        AuthoritativeResult::PrimaryError(msg) => Some(msg),
        _ => None,
    };

    // One total deadline covers both sending Close and waiting for the peer's
    // acknowledgement. A send failure or deadline expiry is followed
    // immediately by forced release when the supervisor drops both halves.
    let graceful_close = async {
        ws_sender
            .send(WsMessage::Close(None))
            .await
            .map_err(|e| format!("failed to send Close frame: {e}"))?;

        loop {
            match ws_receiver.next().await {
                Some(Ok(WsMessage::Close(_))) => {
                    debug!("handle_file_download: peer acknowledged Close");
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => {
                    debug!("handle_file_download: peer terminated during graceful close");
                    break;
                }
            }
        }

        Ok::<(), String>(())
    };

    match tokio::time::timeout(graceful_close_timeout(), graceful_close).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            warn!("handle_file_download: {e} during cleanup; forced release follows");
            #[cfg(test)]
            notify_cleanup_failure(format!("{e} during cleanup; forced release follows"));
            if let Some(msg) = primary_error {
                debug!("handle_file_download: cleanup failure preserved primary error: {msg}");
            }
        }
        Err(_) => {
            warn!(
                "handle_file_download: graceful shutdown exceeded {}s; forced release follows",
                graceful_close_timeout().as_secs()
            );
            #[cfg(test)]
            notify_cleanup_failure("graceful shutdown timeout; forced release follows".to_string());
            if let Some(msg) = primary_error {
                debug!("handle_file_download: cleanup timeout preserved primary error: {msg}");
            }
        }
    }
}

/// Shared post-connect primary-error path for [`run_download_supervisor`]:
/// send the `FILE_DOWNLOAD_ERROR` message (when `error_msg` is `Some`), run
/// unified cleanup with the given primary error, then return. The caller
/// returns immediately after this call.
async fn fail_download(
    ws_sender: &mut WsSender,
    ws_receiver: &mut WsReceiver,
    uuid: &str,
    error_msg: Option<&str>,
    primary_msg: String,
) {
    if let Some(error_msg) = error_msg {
        send_file_error(ws_sender, uuid, error_msg, FILE_DOWNLOAD_ERROR).await;
    }
    cleanup_download(
        ws_sender,
        ws_receiver,
        AuthoritativeResult::PrimaryError(primary_msg),
    )
    .await;
}

fn log_job_lookup_error(prefix: &str, job_id: i64, err: &JobLookupError) {
    match err {
        JobLookupError::NotSubmitted => {
            warn!("{prefix}: Job is not submitted, sending error");
        }
        JobLookupError::NotFound => {
            warn!("{prefix}: Job {} not found in database", job_id);
        }
        JobLookupError::Database(e) => {
            warn!("{prefix}: Database error for job {}: {}", job_id, e);
        }
    }
}

/// Per-transfer mutable state owned by the supervisor. Encapsulates
/// authoritative result selection, transmitted-byte accounting, and the
/// pending chunk that survives a Sending-phase peer input branch.
#[derive(Debug)]
struct TransferState {
    authoritative: AuthoritativeResult,
    transmitted_bytes: u64,
    expected_size: u64,
    pending_chunk_bytes: Option<Bytes>,
    pending_chunk_len: usize,
}

impl TransferState {
    fn new(expected_size: u64) -> Self {
        Self {
            authoritative: AuthoritativeResult::Pending,
            transmitted_bytes: 0,
            expected_size,
            pending_chunk_bytes: None,
            pending_chunk_len: 0,
        }
    }

    fn total_bytes(&self) -> u64 {
        self.transmitted_bytes
    }

    fn expected_size(&self) -> u64 {
        self.expected_size
    }

    fn authoritative(&self) -> &AuthoritativeResult {
        &self.authoritative
    }

    fn take_authoritative(self) -> AuthoritativeResult {
        self.authoritative
    }

    fn set_authoritative(&mut self, result: AuthoritativeResult) {
        // Preserve ordering: a primary error already selected cannot be
        // overwritten by a peer terminal that arrives later.
        if matches!(self.authoritative, AuthoritativeResult::PrimaryError(_))
            && !matches!(result, AuthoritativeResult::PrimaryError(_))
        {
            return;
        }
        self.authoritative = result;
    }

    fn primary(&mut self, msg: &str) -> AuthoritativeResult {
        let result = AuthoritativeResult::PrimaryError(msg.to_string());
        self.set_authoritative(result.clone());
        result
    }

    /// Record a peer terminal event. If a primary error already won, this
    /// returns the preserved primary error so callers can short-circuit.
    fn peer_terminal(&mut self, msg: String) -> AuthoritativeResult {
        if matches!(self.authoritative, AuthoritativeResult::PrimaryError(_)) {
            return self.authoritative.clone();
        }
        let result = AuthoritativeResult::PeerTerminal(msg);
        self.authoritative = result.clone();
        result
    }
}

impl AuthoritativeResult {
    fn is_primary(&self) -> bool {
        matches!(self, Self::PrimaryError(_))
    }
}

async fn send_file_error<S, E>(ws_sender: &mut S, uuid: &str, error_msg: &str, msg_id: u32)
where
    S: Sink<WsMessage, Error = E> + Unpin,
    E: std::fmt::Display,
{
    let mut result = Message::new(msg_id, Priority::Highest, uuid);
    result.push_string(error_msg);
    if let Err(e) = ws_sender
        .send(WsMessage::Binary(result.get_data().clone().into()))
        .await
    {
        warn!(
            "send_file_error: Failed to send error message (msg_id={}): {}",
            msg_id, e
        );
    }
}

/// Send the `SERVER_READY` acknowledgement for a file-upload connection. When
/// the send fails, a `FILE_UPLOAD_ERROR` is queued on the primary WebSocket so
/// the client is still notified even though the file connection is unusable.
/// Returns `true` when the acknowledgement was sent, `false` on failure.
async fn send_server_ready_ack<S, E>(ws_sender: &mut S, uuid: &str) -> bool
where
    S: Sink<WsMessage, Error = E> + Unpin,
    E: std::fmt::Display,
{
    let ready_msg = Message::new(SERVER_READY, Priority::Highest, uuid);
    if let Err(e) = ws_sender
        .send(WsMessage::Binary(ready_msg.get_data().clone().into()))
        .await
    {
        warn!("handle_file_upload_internal: Failed to send SERVER_READY ack: {e}");
        let mut error_msg = Message::new(FILE_UPLOAD_ERROR, Priority::Highest, uuid);
        error_msg.push_string(&format!("Failed to send SERVER_READY ack: {e}"));
        get_websocket_client().queue_message(
            uuid.to_string(),
            error_msg.get_data().clone(),
            Priority::Highest,
        );
        return false;
    }
    true
}

/// Queue a `FILE_DOWNLOAD_ERROR`/`FILE_UPLOAD_ERROR` on the primary WebSocket
/// when the dedicated file WebSocket could not be established at all. The file
/// connection is unusable in this case, so the error is delivered over the main
/// connection to stop the client hanging on a transfer that will never start.
fn queue_file_error_on_main_ws(uuid: &str, error_msg: &str, msg_id: u32) {
    warn!("{uuid}: file websocket connect failed, notifying client: {error_msg}");
    let mut error_message = Message::new(msg_id, Priority::Highest, uuid);
    error_message.push_string(error_msg);
    get_websocket_client().queue_message(
        uuid.to_string(),
        error_message.get_data().clone(),
        Priority::Highest,
    );
}

struct UploadFields {
    uuid: String,
    job_id: i64,
    bundle_hash: String,
    target_path: String,
    file_size: u64,
}

fn parse_upload_fields(msg: &mut Message) -> UploadFields {
    UploadFields {
        uuid: msg.source.clone(),
        job_id: i64::from(msg.pop_uint()),
        bundle_hash: msg.pop_string(),
        target_path: msg.pop_string(),
        file_size: msg.pop_ulong(),
    }
}

pub fn handle_file_upload(msg: Message) {
    // Read config BEFORE spawning to capture the correct URL for this upload
    let ws_endpoint = crate::config::get_websocket_endpoint();

    handle_file_upload_with_url(msg, ws_endpoint);
}

pub(crate) fn handle_file_upload_with_url(mut msg: Message, ws_endpoint: String) {
    let fields = parse_upload_fields(&mut msg);

    handle_file_upload_internal(
        fields.uuid,
        fields.job_id,
        fields.bundle_hash,
        fields.target_path,
        fields.file_size,
        ws_endpoint,
    );
}

/// Open the upload target for writing, logging the failure. The target is
/// opened lazily on the first chunk (and on `FILE_UPLOAD_COMPLETE` for
/// zero-byte uploads) so an upload that never writes data does not truncate a
/// pre-existing file.
async fn open_upload_file(full_path: &Path) -> Option<File> {
    match File::create(full_path).await {
        Ok(file) => Some(file),
        Err(e) => {
            warn!("Failed to create file: {}", e);
            None
        }
    }
}

fn handle_file_upload_internal(
    uuid: String,
    job_id: i64,
    bundle_hash: String,
    mut target_path: String,
    file_size: u64,
    ws_endpoint: String,
) {
    tokio::spawn(async move {
        let Some((mut ws_sender, mut ws_receiver)) =
            connect_file_ws(&ws_endpoint, &uuid, "", "file upload").await
        else {
            queue_file_error_on_main_ws(
                &uuid,
                "Failed to connect to file websocket",
                FILE_UPLOAD_ERROR,
            );
            return;
        };

        if !send_server_ready_ack(&mut ws_sender, &uuid).await {
            return;
        }

        let working_directory = match resolve_working_directory_for_job(
            job_id,
            &bundle_hash,
            json!(target_path.clone()),
            "file_upload",
            "handle_file_upload_internal",
        )
        .await
        {
            Ok(working_directory) => working_directory,
            Err(err) => {
                log_job_lookup_error("handle_file_upload_internal", job_id, &err);
                return fail_upload(&mut ws_sender, &uuid, &err.client_message(), None).await;
            }
        };

        target_path = target_path.trim_start_matches('/').to_string();

        let full_path = Path::new(&working_directory).join(&target_path);

        if !validate_path_is_within(&full_path, &working_directory).await {
            return fail_upload(
                &mut ws_sender,
                &uuid,
                "Target path for file upload is outside the working directory",
                None,
            )
            .await;
        }

        // Create parent directories if needed
        if let Some(parent) = full_path.parent() {
            if let Err(e) = fs::create_dir_all(parent).await {
                warn!(
                    "handle_file_upload_internal: Failed to create parent directory {:?}: {}",
                    parent, e
                );
                return fail_upload(
                    &mut ws_sender,
                    &uuid,
                    &format!("Failed to create parent directory: {e}"),
                    None,
                )
                .await;
            }
        }

        // Open the target lazily: a failed upload that never writes a chunk must
        // not truncate or delete a pre-existing file.
        let mut file: Option<File> = None;

        let mut received_size = 0u64;
        let upload_start = std::time::Instant::now();
        loop {
            let ws_msg = match ws_receiver.next().await {
                Some(Ok(ws_msg)) => ws_msg,
                Some(Err(e)) => {
                    warn!(
                        "handle_file_upload_internal: websocket receive error during upload: {}",
                        e
                    );
                    break;
                }
                None => break,
            };
            if let WsMessage::Binary(data) = ws_msg {
                let mut m = Message::from_data(data.to_vec());
                if m.id == FILE_UPLOAD_CHUNK {
                    let chunk = m.pop_bytes();
                    let chunk_len = chunk.len() as u64;
                    // A zero-length chunk carries no data: treat it as a no-op so
                    // it cannot open (and truncate) the target before any bytes
                    // are written.
                    if chunk_len == 0 {
                        continue;
                    }
                    // Use saturating arithmetic so an overflowing chunk_len can't wrap
                    // past u64::MAX and bypass the size guard on untrusted wire data.
                    if chunk_len > file_size.saturating_sub(received_size) {
                        let partial_path = file.as_ref().map(|_| full_path.as_path());
                        return fail_upload(
                            &mut ws_sender,
                            &uuid,
                            &format!(
                                "File size mismatch: expected {file_size}, got {}",
                                received_size.saturating_add(chunk_len)
                            ),
                            partial_path,
                        )
                        .await;
                    }
                    if file.is_none() {
                        let Some(opened) = open_upload_file(&full_path).await else {
                            return fail_upload(
                                &mut ws_sender,
                                &uuid,
                                "Failed to open target file for writing",
                                None,
                            )
                            .await;
                        };
                        file = Some(opened);
                    }
                    let write_result = if force_upload_write_failure() {
                        Err(std::io::Error::other("forced write failure"))
                    } else {
                        // Invariant: the target was opened immediately above.
                        file.as_mut()
                            .expect("upload file opened before first write")
                            .write_all(&chunk)
                            .await
                    };
                    if let Err(e) = write_result {
                        warn!("Failed to write chunk: {}", e);
                        return fail_upload(
                            &mut ws_sender,
                            &uuid,
                            "Failed to write chunk to file",
                            Some(&full_path),
                        )
                        .await;
                    }
                    received_size += chunk_len;
                } else if m.id == FILE_UPLOAD_COMPLETE {
                    if received_size != file_size {
                        let partial_path = file.as_ref().map(|_| full_path.as_path());
                        return fail_upload(
                            &mut ws_sender,
                            &uuid,
                            &format!(
                                "File size mismatch: expected {file_size}, got {received_size}"
                            ),
                            partial_path,
                        )
                        .await;
                    }
                    if file.is_none() {
                        // Zero-byte upload: no chunk arrived, so create the
                        // (empty) target now.
                        let Some(opened) = open_upload_file(&full_path).await else {
                            return fail_upload(
                                &mut ws_sender,
                                &uuid,
                                "Failed to open target file for writing",
                                None,
                            )
                            .await;
                        };
                        file = Some(opened);
                    }
                    // Invariant: the target was opened above.
                    let upload_file = file.as_mut().expect("upload file opened before finalize");
                    if !finalize_upload_file(upload_file, &full_path, &mut ws_sender, &uuid).await {
                        return;
                    }
                    drop(file);
                    send_upload_complete(&mut ws_sender, &uuid).await;
                    send_upload_close(&mut ws_sender).await;
                    debug!(
                        "handle_file_upload: uploaded {} bytes in {:?}",
                        received_size,
                        upload_start.elapsed()
                    );
                    return;
                }
            } else if let WsMessage::Close(_) = ws_msg {
                warn!("handle_file_upload: peer sent Close before FILE_UPLOAD_COMPLETE");
                break;
            }
        }

        // Connection dropped before FILE_UPLOAD_COMPLETE. Remove the partial
        // file only if this upload actually created it, so a pre-existing
        // target survives a failure that never wrote a chunk.
        if file.is_some() {
            warn!("handle_file_upload: connection dropped before FILE_UPLOAD_COMPLETE, removing partial file");
            remove_partial_file(&full_path).await;
        }
    });
}

/// Shared post-connect error path for [`handle_file_upload_internal`]: remove
/// the partial file (when `partial_path` is `Some`), send the
/// `FILE_UPLOAD_ERROR` message, then return. The caller returns immediately
/// after this call.
async fn fail_upload<S, E>(
    ws_sender: &mut S,
    uuid: &str,
    error_msg: &str,
    partial_path: Option<&Path>,
) where
    S: Sink<WsMessage, Error = E> + Unpin,
    E: std::fmt::Display,
{
    if let Some(full_path) = partial_path {
        remove_partial_file(full_path).await;
    }
    send_file_error(ws_sender, uuid, error_msg, FILE_UPLOAD_ERROR).await;
    send_upload_close(ws_sender).await;
}

fn build_file_ws_request(
    ws_endpoint: &str,
    token: &str,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, String> {
    let mut request = ws_endpoint
        .into_client_request()
        .map_err(|e| format!("invalid websocket endpoint: {e}"))?;
    let auth_value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|e| format!("invalid authorization header: {e}"))?;
    request.headers_mut().insert(AUTHORIZATION, auth_value);
    Ok(request)
}

/// Wait for a `SERVER_READY` message with a 10-second timeout. Tests may
/// shrink the deadline via [`set_server_ready_timeout_for_test`]. Delegates
/// to [`validate_server_ready`], logging the failure reason on error.
async fn wait_for_server_ready(ws_receiver: &mut WsReceiver) -> Option<Message> {
    match validate_server_ready(ws_receiver).await {
        Ok(msg) => Some(msg),
        Err(reason) => {
            warn!("{reason}");
            None
        }
    }
}

async fn connect_file_ws(
    ws_endpoint: &str,
    uuid: &str,
    prefix: &str,
    operation: &str,
) -> Option<(WsSender, WsReceiver)> {
    let (ws_sender, mut ws_receiver) =
        connect_file_ws_raw(ws_endpoint, uuid, prefix, operation).await?;

    if wait_for_server_ready(&mut ws_receiver).await.is_none() {
        warn!("{prefix}Failed to receive SERVER_READY");
        return None;
    }

    Some((ws_sender, ws_receiver))
}

/// Establish an authenticated file WebSocket and transfer ownership of both
/// halves to the caller before any application-level readiness validation.
///
/// Downloads use this seam so their lifecycle owner can converge every
/// post-connect readiness outcome on unified cleanup. Uploads continue through
/// `connect_file_ws`, preserving their existing connect-and-ready behaviour.
async fn connect_file_ws_raw(
    ws_endpoint: &str,
    uuid: &str,
    prefix: &str,
    operation: &str,
) -> Option<(WsSender, WsReceiver)> {
    let request = match build_file_ws_request(ws_endpoint, uuid) {
        Ok(request) => request,
        Err(e) => {
            warn!("{prefix}Failed to build {operation} request: {e}");
            return None;
        }
    };

    let (ws_stream, _) =
        match tokio::time::timeout(file_ws_connect_timeout(), connect_async(request)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                warn!("{prefix}Failed to connect for {operation}: {e}");
                return None;
            }
            Err(_) => {
                warn!(
                    "{prefix}Timed out connecting for {operation} after {}s",
                    file_ws_connect_timeout().as_secs()
                );
                return None;
            }
        };

    // Test seam: shrink the socket send buffer so a file-chunk send blocks,
    // letting a peer terminal event win the send select's incoming arm
    // deterministically. No-op when no size is set.
    #[cfg(test)]
    if let Some(buf) = *TEST_FILE_WS_SNDBUF
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
    {
        use std::os::fd::AsRawFd;
        let tcp = ws_stream.get_ref().get_ref();
        let sndbuf = buf as libc::c_int;
        // SAFETY: `tcp` owns a valid socket descriptor and `sndbuf` remains
        // alive for the duration of this setsockopt call.
        let result = unsafe {
            libc::setsockopt(
                tcp.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const sndbuf).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        let _ = result;
    }

    Some(ws_stream.split())
}

async fn validate_path_is_within(target_path: &Path, working_directory: &str) -> bool {
    let Ok(canonical_working) = fs::canonicalize(working_directory).await else {
        return false;
    };

    // Canonicalize the full target path (if it exists)
    if let Ok(canonical_target) = fs::canonicalize(target_path).await {
        return canonical_target.starts_with(&canonical_working);
    }

    // For non-existent paths (e.g., uploads), build the longest existing prefix
    // by checking parent directories, then verify no path components escape.
    let mut current = target_path.to_path_buf();
    // Walk up until we find a path that exists
    loop {
        if current.exists() {
            break;
        }
        if !current.pop() {
            return false;
        }
    }

    let Ok(canonical_prefix) = fs::canonicalize(&current).await else {
        return false;
    };

    if !canonical_prefix.starts_with(&canonical_working) {
        return false;
    }

    // Verify remaining components don't contain parent dir references and that
    // no intermediate component is a symlink. `exists()` above follows
    // symlinks, so a dangling symlink is treated as non-existent and popped
    // past; reject it here instead of writing through it.
    let remaining = target_path.strip_prefix(&current).unwrap_or(target_path);
    let mut cumulative = current;
    for component in remaining.components() {
        if matches!(component, Component::ParentDir) {
            return false;
        }
        cumulative.push(component);
        if let Ok(metadata) = fs::symlink_metadata(&cumulative).await {
            if metadata.file_type().is_symlink() {
                return false;
            }
        }
    }

    true
}

/// Async file-finalization surface required by `finalize_upload_file`.
/// Abstracted so unit tests can inject flush/sync failures.
trait FinalizeFile {
    async fn flush(&mut self) -> std::io::Result<()>;
    async fn sync_all(&mut self) -> std::io::Result<()>;
}

impl FinalizeFile for File {
    async fn flush(&mut self) -> std::io::Result<()> {
        AsyncWriteExt::flush(self).await
    }

    async fn sync_all(&mut self) -> std::io::Result<()> {
        File::sync_all(self).await
    }
}

/// Remove a partial upload file, logging (rather than silently ignoring) any
/// failure so an unremovable partial file is diagnosable in the logs.
async fn remove_partial_file(full_path: &Path) {
    if let Err(e) = fs::remove_file(full_path).await {
        warn!(
            "handle_file_upload_internal: Failed to remove partial file {:?}: {}",
            full_path, e
        );
    }
}

/// Send the `FILE_UPLOAD_COMPLETE` acknowledgement for a finished upload.
/// The file is already finalized at this point, so a send failure is only
/// logged (the connection is about to be torn down anyway).
async fn send_upload_complete<S, E>(ws_sender: &mut S, uuid: &str)
where
    S: Sink<WsMessage, Error = E> + Unpin,
    E: std::fmt::Display,
{
    let complete_msg = Message::new(FILE_UPLOAD_COMPLETE, Priority::Highest, uuid);
    if let Err(e) = ws_sender
        .send(WsMessage::Binary(complete_msg.get_data().clone().into()))
        .await
    {
        warn!(
            "handle_file_upload: Failed to send FILE_UPLOAD_COMPLETE: {}",
            e
        );
    }
}

/// Send a normal WebSocket Close frame to end an upload connection cleanly.
/// A send failure is only logged (the connection is about to be torn down).
async fn send_upload_close<S, E>(ws_sender: &mut S)
where
    S: Sink<WsMessage, Error = E> + Unpin,
    E: std::fmt::Display,
{
    if let Err(e) = ws_sender.send(WsMessage::Close(None)).await {
        warn!("handle_file_upload: Failed to send Close frame: {e}");
    }
}

/// Flush and sync the uploaded file to disk. On failure, removes the partial
/// file and sends the upload error, returning `false`.
async fn finalize_upload_file<F, S, E>(
    file: &mut F,
    full_path: &Path,
    ws_sender: &mut S,
    uuid: &str,
) -> bool
where
    F: FinalizeFile,
    S: Sink<WsMessage, Error = E> + Unpin,
    E: std::fmt::Display,
{
    if let Err(e) = file.flush().await {
        warn!("Failed to flush uploaded file: {}", e);
        fail_upload(
            ws_sender,
            uuid,
            "Failed to finalize uploaded file",
            Some(full_path),
        )
        .await;
        return false;
    }
    if let Err(e) = file.sync_all().await {
        warn!("Failed to sync uploaded file: {}", e);
        fail_upload(
            ws_sender,
            uuid,
            "Failed to finalize uploaded file",
            Some(full_path),
        )
        .await;
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::{DB_RESPONSE, UPLOAD_FILE};
    use crate::tests::fixtures::websocket_server_fixture::{
        CloseHandshakeBehaviour, ServerReadyBehaviour, WebsocketServerConfig,
        WebsocketServerFixture,
    };
    use crate::websocket::{
        reset_websocket_client_for_test, set_websocket_client, MockWebsocketClient,
    };
    use mockall::predicate::{always, eq};
    use std::fs;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone, Default)]
    struct VecWriter(Arc<Mutex<Vec<u8>>>);

    impl VecWriter {
        fn new() -> Self {
            Self::default()
        }

        fn into_string(self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap_or_default()
        }
    }

    impl<'a> MakeWriter<'a> for VecWriter {
        type Writer = VecWriterGuard;

        fn make_writer(&'a self) -> Self::Writer {
            VecWriterGuard(self.0.clone())
        }
    }

    struct VecWriterGuard(Arc<Mutex<Vec<u8>>>);

    impl Write for VecWriterGuard {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture_logs<F: FnOnce()>(f: F) -> String {
        let writer = VecWriter::new();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(writer.clone())
            .with_ansi(false)
            .with_target(true)
            .with_level(true)
            .with_max_level(tracing::Level::INFO)
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        writer.into_string()
    }

    static TEST_MUTEX: Mutex<()> = Mutex::new(());

    fn make_job_lookup_response(submitting: bool, working_directory: &str) -> Message {
        let mut resp = Message::new(DB_RESPONSE, Priority::Highest, "database");
        resp.push_uint(1);
        resp.push_ulong(11);
        resp.push_ulong(22);
        resp.push_ulong(33);
        resp.push_bool(submitting);
        resp.push_uint(4);
        resp.push_string("bundle-hash");
        resp.push_string(working_directory);
        resp.push_bool(true);
        resp.push_bool(false);
        resp.push_bool(false);
        resp
    }

    fn run_validate(target: &Path, working_dir: &str) -> bool {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(validate_path_is_within(target, working_dir))
    }

    fn run_collect(entry: tokio::fs::DirEntry, working_dir: &str) -> Option<(String, bool, u64)> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(collect_dir_entry(entry, working_dir))
    }

    fn collect_entries(dir: &Path) -> Vec<tokio::fs::DirEntry> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut entries = tokio::fs::read_dir(dir).await.unwrap();
            let mut out = Vec::new();
            while let Ok(Some(entry)) = entries.next_entry().await {
                out.push(entry);
            }
            out
        })
    }

    struct FailingDirEntrySource;

    impl DirEntrySource for FailingDirEntrySource {
        async fn next_entry(&mut self) -> std::io::Result<Option<tokio::fs::DirEntry>> {
            Err(std::io::Error::other("simulated read failure"))
        }
    }

    struct EmptyDirEntrySource;

    impl DirEntrySource for EmptyDirEntrySource {
        async fn next_entry(&mut self) -> std::io::Result<Option<tokio::fs::DirEntry>> {
            Ok(None)
        }
    }

    struct CountHandler<'a> {
        count: &'a mut usize,
    }

    impl DirEntryHandler for CountHandler<'_> {
        async fn handle(&mut self, _entry: tokio::fs::DirEntry) {
            *self.count += 1;
        }
    }

    struct NameCollector<'a> {
        names: &'a mut std::collections::BTreeSet<String>,
    }

    impl DirEntryHandler for NameCollector<'_> {
        async fn handle(&mut self, entry: tokio::fs::DirEntry) {
            self.names
                .insert(entry.file_name().to_string_lossy().into_owned());
        }
    }

    #[test]
    fn for_each_dir_entry_logs_warning_and_stops_on_next_entry_error() {
        let logs = capture_logs(|| {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let mut source = FailingDirEntrySource;
                let mut count = 0usize;
                let mut handler = CountHandler { count: &mut count };
                for_each_dir_entry(&mut source, Path::new("/tmp"), &mut handler).await;
                assert_eq!(count, 0, "no entries should be visited on error");
            });
        });
        assert!(
            logs.contains("handle_file_list: failed to read directory entry"),
            "expected next_entry failure warning, got: {logs}"
        );
    }

    #[test]
    fn for_each_dir_entry_stops_cleanly_at_end_of_stream() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut source = EmptyDirEntrySource;
            let mut count = 0usize;
            let mut handler = CountHandler { count: &mut count };
            for_each_dir_entry(&mut source, Path::new("/tmp"), &mut handler).await;
            assert_eq!(count, 0);
        });
    }

    #[test]
    fn cap_file_count_returns_normal_value() {
        assert_eq!(cap_file_count(0), 0);
        assert_eq!(cap_file_count(42), 42);
        assert_eq!(cap_file_count(u32::MAX as usize), u32::MAX);
    }

    #[test]
    fn cap_file_count_caps_oversized_listing_to_max() {
        assert_eq!(cap_file_count(u32::MAX as usize + 1), u32::MAX);
        assert_eq!(cap_file_count(usize::MAX), u32::MAX);
    }

    #[test]
    fn cap_file_count_truncation_is_logged() {
        let logs = capture_logs(|| {
            let _ = cap_file_count(u32::MAX as usize + 1);
        });
        assert!(
            logs.contains("file listing truncated"),
            "expected truncation warning, got: {logs}"
        );
    }

    #[test]
    fn for_each_dir_entry_visits_all_entries_in_directory() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("a.txt"), "a").unwrap();
        fs::write(tmp.path().join("b.txt"), "b").unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut entries = tokio::fs::read_dir(tmp.path()).await.unwrap();
            let mut names = std::collections::BTreeSet::new();
            let mut handler = NameCollector { names: &mut names };
            for_each_dir_entry(&mut entries, tmp.path(), &mut handler).await;
            assert_eq!(names.len(), 2);
            assert!(names.contains("a.txt"));
            assert!(names.contains("b.txt"));
        });
    }

    #[test]
    fn read_dir_into_logs_warning_and_skips_handler_when_read_dir_fails() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("a.txt");
        fs::write(&file, "a").unwrap();
        let logs = capture_logs(|| {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let mut count = 0usize;
                let mut handler = CountHandler { count: &mut count };
                read_dir_into(&file, &mut handler).await;
                assert_eq!(
                    count, 0,
                    "handler should never be called on read_dir failure"
                );
            });
        });
        assert!(
            logs.contains("handle_file_list: failed to read directory"),
            "expected read_dir failure warning, got: {logs}"
        );
    }

    #[test]
    fn test_path_within_working_dir() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        let sub = tmp.path().join("subdir");
        fs::create_dir(&sub).unwrap();
        let file = sub.join("test.txt");
        fs::write(&file, "data").unwrap();

        assert!(run_validate(&file, &wd), "file inside wd should pass");
        assert!(run_validate(&sub, &wd), "subdir inside wd should pass");
        assert!(run_validate(tmp.path(), &wd), "wd itself should pass");
    }

    #[test]
    fn validate_list_target_is_directory_accepts_dir_rejects_file_and_logs_metadata_failure() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let tmp = TempDir::new().unwrap();
        let subdir = tmp.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        let file = tmp.path().join("file.txt");
        fs::write(&file, "data").unwrap();
        let missing = tmp.path().join("missing");

        assert!(
            rt.block_on(validate_list_target_is_directory(&subdir))
                .is_ok(),
            "existing directory should be accepted"
        );

        assert!(
            rt.block_on(validate_list_target_is_directory(&file))
                .is_err(),
            "existing file should be rejected"
        );

        let logs = capture_logs(|| {
            assert!(
                rt.block_on(validate_list_target_is_directory(&missing))
                    .is_err(),
                "metadata failure should be rejected"
            );
        });
        assert!(
            logs.contains("handle_file_list: Failed to get file metadata"),
            "expected metadata failure warning, got: {logs}"
        );
    }

    #[test]
    fn test_path_outside_working_dir() {
        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        let file = outside.path().join("secret.txt");
        fs::write(&file, "data").unwrap();

        assert!(!run_validate(&file, &wd), "file outside wd should fail");
    }

    #[test]
    fn test_path_traversal_escape() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        let escape = tmp.path().join("..").join("..").join("etc").join("passwd");
        assert!(!run_validate(&escape, &wd), "path traversal should fail");

        // Double-dot that resolves within wd is valid (canonicalization collapses it)
        let sub = tmp.path().join("subdir").join("..").join("subdir");
        fs::create_dir(tmp.path().join("subdir")).unwrap();
        assert!(
            run_validate(&sub, &wd),
            ".. that resolves inside wd should pass"
        );

        // Double-dot that resolves outside wd should fail
        let outside_escape = tmp.path().join("..").join("..").join("tmp");
        assert!(
            !run_validate(&outside_escape, &wd),
            ".. that resolves outside wd should fail"
        );
    }

    #[test]
    fn test_non_existent_path_for_upload() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        let new_file = tmp.path().join("new_dir").join("new_file.txt");
        // Neither new_dir nor new_file exists yet — upload case
        assert!(
            run_validate(&new_file, &wd),
            "non-existent path within wd should pass"
        );

        let escape = tmp.path().join("..").join("outside_file.txt");
        assert!(
            !run_validate(&escape, &wd),
            "non-existent path escaping wd should fail"
        );
    }

    #[test]
    fn test_symlink_to_outside_rejected() {
        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, "data").unwrap();
        let link = tmp.path().join("link_to_outside");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, &link).unwrap();

        assert!(!run_validate(&link, &wd), "symlink to outside should fail");
    }

    #[test]
    fn test_symlink_within_working_dir_allowed() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        let target = tmp.path().join("data.txt");
        fs::write(&target, "data").unwrap();
        let link = tmp.path().join("link_to_data");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(
            run_validate(&link, &wd),
            "symlink to a file inside wd should pass"
        );
    }

    #[test]
    fn test_dangling_symlink_to_outside_rejected() {
        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        let absent_target = outside.path().join("new_file.txt");
        let link = tmp.path().join("dangling_link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&absent_target, &link).unwrap();

        assert!(
            !run_validate(&link, &wd),
            "dangling symlink to outside should fail"
        );
    }

    #[test]
    fn test_invalid_working_directory() {
        let tmp = TempDir::new().unwrap();
        let wd = "/nonexistent/path/that/does/not/exist";
        let file = tmp.path().join("test.txt");
        fs::write(&file, "data").unwrap();

        assert!(!run_validate(&file, wd), "invalid wd should fail");
    }

    #[test]
    fn test_non_existent_path_with_all_parents_outside() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        let escape = Path::new("/").join("etc").join("nonexistent_file");
        assert!(
            !run_validate(&escape, &wd),
            "path at root outside wd should fail"
        );
    }

    #[test]
    fn test_non_existent_path_rejects_parent_dir_in_suffix() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        let sub = tmp.path().join("uploads");
        fs::create_dir(&sub).unwrap();

        // Prefix exists inside wd, but remaining suffix climbs out via "..".
        let escape = sub.join("..").join("..").join("etc").join("passwd");
        assert!(
            !run_validate(&escape, &wd),
            "non-existent path with .. in suffix should fail"
        );

        let nested_escape = sub.join("nested").join("..").join("..").join("outside.txt");
        assert!(
            !run_validate(&nested_escape, &wd),
            "nested non-existent path with .. in suffix should fail"
        );
    }

    #[test]
    fn test_build_file_ws_request_sets_bearer_header() {
        let request = build_file_ws_request("ws://127.0.0.1:9001/ws/", "test-token").unwrap();

        assert_eq!(request.uri().to_string(), "ws://127.0.0.1:9001/ws/");
        assert_eq!(
            request.headers().get(AUTHORIZATION).unwrap(),
            "Bearer test-token"
        );
    }

    #[test]
    fn test_build_file_ws_request_accepts_wss_endpoint() {
        let request = build_file_ws_request("wss://example.com:443/ws/", "secure-token").unwrap();

        assert_eq!(request.uri().to_string(), "wss://example.com:443/ws/");
        assert_eq!(
            request.headers().get(AUTHORIZATION).unwrap(),
            "Bearer secure-token"
        );
    }

    #[test]
    fn test_build_file_ws_request_rejects_invalid_endpoint() {
        let err = build_file_ws_request("not a websocket url", "test-token").unwrap_err();
        assert!(err.contains("invalid websocket endpoint"));
    }

    #[test]
    fn test_build_file_ws_request_rejects_invalid_token() {
        let err =
            build_file_ws_request("ws://127.0.0.1:9001/ws/", "token\nwith-newline").unwrap_err();
        assert!(err.contains("invalid authorization header"));
    }

    #[test]
    fn parse_upload_fields_reads_wire_order() {
        let mut msg = Message::new(UPLOAD_FILE, Priority::Highest, "uuid-123");
        msg.push_uint(42);
        msg.push_string("bundle-hash");
        msg.push_string("/data/out.txt");
        msg.push_ulong(1024);

        let mut resp = Message::from_data(msg.get_data().clone());
        let fields = parse_upload_fields(&mut resp);

        assert_eq!(fields.uuid, "uuid-123");
        assert_eq!(fields.job_id, 42);
        assert_eq!(fields.bundle_hash, "bundle-hash");
        assert_eq!(fields.target_path, "/data/out.txt");
        assert_eq!(fields.file_size, 1024);
    }

    #[test]
    fn classify_incoming_none_is_eof() {
        assert!(matches!(classify_incoming(None), IncomingEvent::Eof));
    }

    #[test]
    fn classify_incoming_close_frame_is_close() {
        let incoming = Some(Ok(WsMessage::Close(None)));
        assert!(matches!(classify_incoming(incoming), IncomingEvent::Close));
    }

    #[test]
    fn classify_incoming_pause_message_is_pause() {
        let msg = Message::new(PAUSE_FILE_CHUNK_STREAM, Priority::Lowest, "server");
        let incoming = Some(Ok(WsMessage::Binary(msg.get_data().clone().into())));
        assert!(matches!(classify_incoming(incoming), IncomingEvent::Pause));
    }

    #[test]
    fn classify_incoming_resume_message_is_resume() {
        let msg = Message::new(RESUME_FILE_CHUNK_STREAM, Priority::Lowest, "server");
        let incoming = Some(Ok(WsMessage::Binary(msg.get_data().clone().into())));
        assert!(matches!(classify_incoming(incoming), IncomingEvent::Resume));
    }

    #[test]
    fn classify_incoming_unknown_binary_is_ignored() {
        let msg = Message::new(FILE_CHUNK, Priority::Lowest, "server");
        let incoming = Some(Ok(WsMessage::Binary(msg.get_data().clone().into())));
        assert!(matches!(
            classify_incoming(incoming),
            IncomingEvent::Ignored
        ));
    }

    #[test]
    fn classify_incoming_text_frame_is_ignored() {
        let incoming = Some(Ok(WsMessage::Text("hello".into())));
        assert!(matches!(
            classify_incoming(incoming),
            IncomingEvent::Ignored
        ));
    }

    #[test]
    fn classify_incoming_error_is_error() {
        let incoming = Some(Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed));
        assert!(matches!(
            classify_incoming(incoming),
            IncomingEvent::Error(_)
        ));
    }

    fn drain_stream(
        items: Vec<Result<WsMessage, tokio_tungstenite::tungstenite::Error>>,
        is_paused: &Arc<AtomicBool>,
        resume_notify: &Arc<Notify>,
        state: &mut TransferState,
    ) -> Option<LoopStep> {
        // Chain with `pending()` so the stream never ends: after the buffered
        // items are drained, `next()` pends instead of signalling EOF, letting
        // the test exercise non-terminal branches.
        let mut stream = futures_util::stream::iter(items).chain(futures_util::stream::pending());
        drain_pending_incoming(&mut stream, is_paused, resume_notify, state)
    }

    fn pause_message() -> WsMessage {
        let msg = Message::new(PAUSE_FILE_CHUNK_STREAM, Priority::Lowest, "server");
        WsMessage::Binary(msg.get_data().clone().into())
    }

    fn resume_message() -> WsMessage {
        let msg = Message::new(RESUME_FILE_CHUNK_STREAM, Priority::Lowest, "server");
        WsMessage::Binary(msg.get_data().clone().into())
    }

    #[test]
    fn drain_pending_incoming_no_ready_message_returns_none() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let mut stream = futures_util::stream::pending::<
            Result<WsMessage, tokio_tungstenite::tungstenite::Error>,
        >();
        let step = drain_pending_incoming(&mut stream, &is_paused, &resume_notify, &mut state);
        assert!(
            step.is_none(),
            "a pending stream (no ready message) must yield no immediate step"
        );
    }

    #[test]
    fn drain_pending_incoming_pause_sets_flag_and_returns_none() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let step = drain_stream(
            vec![Ok(pause_message())],
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(step.is_none(), "Pause alone must not finish the transfer");
        assert!(
            is_paused.load(Ordering::Acquire),
            "Pause must set the paused flag"
        );
    }

    #[test]
    fn drain_pending_incoming_resume_clears_flag_and_notifies() {
        use futures_util::FutureExt;
        let is_paused = Arc::new(AtomicBool::new(true));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let notified = resume_notify.notified();
        // Pin the waiter so it can be polled after the drain.
        let mut notified = Box::pin(notified);
        let step = drain_stream(
            vec![Ok(resume_message())],
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(step.is_none(), "Resume alone must not finish the transfer");
        assert!(
            !is_paused.load(Ordering::Acquire),
            "Resume must clear the paused flag"
        );
        assert!(
            notified.as_mut().now_or_never().is_some(),
            "Resume must notify the resume waiter"
        );
    }

    #[tokio::test]
    async fn wait_for_terminal_or_resume_resume_branch_clears_flag_and_continues() {
        let server = WebsocketServerFixture::new().await;
        let (_ws_sender, mut ws_receiver) = connect_reading_phase_client(&server).await;

        let is_paused = Arc::new(AtomicBool::new(true));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);

        // Pre-notify the resume waiter so the biased select picks the resume
        // branch: the receiver has no incoming messages and thus pends.
        resume_notify.notify_one();

        let step =
            wait_for_terminal_or_resume(&mut ws_receiver, &is_paused, &resume_notify, &mut state)
                .await;
        assert!(
            matches!(step, LoopStep::Continue),
            "an already-notified resume while paused must continue the transfer"
        );
        assert!(
            !is_paused.load(Ordering::Acquire),
            "Resume must clear the paused flag"
        );
    }

    #[test]
    fn drain_pending_incoming_close_finishes_with_peer_close() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let step = drain_stream(
            vec![Ok(WsMessage::Close(None))],
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(matches!(
            step,
            Some(LoopStep::Finish(AuthoritativeResult::PeerTerminal(msg)))
                if msg == "peer Close"
        ));
    }

    #[test]
    fn drain_pending_incoming_eof_finishes_with_peer_eof() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        // An exhausted `iter` stream yields `None` (stream end), which
        // `classify_incoming` maps to `Eof`.
        let mut stream = futures_util::stream::iter(Vec::<
            Result<WsMessage, tokio_tungstenite::tungstenite::Error>,
        >::new());
        let step = drain_pending_incoming(&mut stream, &is_paused, &resume_notify, &mut state);
        assert!(matches!(
            step,
            Some(LoopStep::Finish(AuthoritativeResult::PeerTerminal(msg)))
                if msg == "peer EOF"
        ));
    }

    #[test]
    fn drain_pending_incoming_error_finishes_with_peer_receive_error() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let step = drain_stream(
            vec![Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed)],
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(matches!(
            step,
            Some(LoopStep::Finish(AuthoritativeResult::PeerTerminal(msg)))
                if msg == "peer receive error: Connection closed normally"
        ));
    }

    #[test]
    fn drain_pending_incoming_ignored_messages_are_skipped() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let ignored = Message::new(FILE_CHUNK, Priority::Lowest, "server");
        let step = drain_stream(
            vec![Ok(WsMessage::Binary(ignored.get_data().clone().into()))],
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(
            step.is_none(),
            "ignored messages must be skipped without finishing"
        );
        assert!(
            !is_paused.load(Ordering::Acquire),
            "ignored messages must not change pause state"
        );
    }

    #[test]
    fn drain_pending_incoming_applies_pause_before_later_close() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let step = drain_stream(
            vec![Ok(pause_message()), Ok(WsMessage::Close(None))],
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(is_paused.load(Ordering::Acquire), "Pause must be applied");
        assert!(matches!(
            step,
            Some(LoopStep::Finish(AuthoritativeResult::PeerTerminal(msg)))
                if msg == "peer Close"
        ));
    }

    #[test]
    fn handle_incoming_event_pause_sets_flag_and_continues() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let step = handle_incoming_event(
            Some(Ok(pause_message())),
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(matches!(step, LoopStep::Continue), "Pause must continue");
        assert!(
            is_paused.load(Ordering::Acquire),
            "Pause must set the paused flag"
        );
    }

    #[test]
    fn handle_incoming_event_resume_clears_flag_and_notifies() {
        use futures_util::FutureExt;
        let is_paused = Arc::new(AtomicBool::new(true));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let notified = resume_notify.notified();
        // Pin the waiter so it can be polled after the event is handled.
        let mut notified = Box::pin(notified);
        let step = handle_incoming_event(
            Some(Ok(resume_message())),
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(matches!(step, LoopStep::Continue), "Resume must continue");
        assert!(
            !is_paused.load(Ordering::Acquire),
            "Resume must clear the paused flag"
        );
        assert!(
            notified.as_mut().now_or_never().is_some(),
            "Resume must notify the resume waiter"
        );
    }

    #[tokio::test]
    async fn pause_after_resume_discards_stale_resume_permit() {
        use futures_util::FutureExt;

        let server = WebsocketServerFixture::new().await;
        let (_ws_sender, mut ws_receiver) = connect_reading_phase_client(&server).await;

        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);

        let step = drain_stream(
            vec![
                Ok(pause_message()),
                Ok(resume_message()),
                Ok(pause_message()),
            ],
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(step.is_none(), "the buffered sequence must not finish");
        assert!(
            is_paused.load(Ordering::Acquire),
            "the trailing Pause must leave the transfer paused"
        );

        let step =
            wait_for_terminal_or_resume(&mut ws_receiver, &is_paused, &resume_notify, &mut state)
                .now_or_never();
        assert!(
            step.is_none(),
            "a trailing Pause must not be cancelled by a stale Resume permit"
        );
        assert!(
            is_paused.load(Ordering::Acquire),
            "the transfer must remain paused"
        );
    }

    #[test]
    fn handle_incoming_event_close_finishes_with_peer_close() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let step = handle_incoming_event(
            Some(Ok(WsMessage::Close(None))),
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(matches!(
            step,
            LoopStep::Finish(AuthoritativeResult::PeerTerminal(msg)) if msg == "peer Close"
        ));
    }

    #[test]
    fn handle_incoming_event_eof_finishes_with_peer_eof() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let step = handle_incoming_event(None, &is_paused, &resume_notify, &mut state);
        assert!(matches!(
            step,
            LoopStep::Finish(AuthoritativeResult::PeerTerminal(msg)) if msg == "peer EOF"
        ));
    }

    #[test]
    fn handle_incoming_event_error_finishes_with_peer_receive_error() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let step = handle_incoming_event(
            Some(Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed)),
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(matches!(
            step,
            LoopStep::Finish(AuthoritativeResult::PeerTerminal(msg))
                if msg == "peer receive error: Connection closed normally"
        ));
    }

    #[test]
    fn handle_incoming_event_ignored_continues() {
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let mut state = TransferState::new(1024);
        let ignored = Message::new(FILE_CHUNK, Priority::Lowest, "server");
        let step = handle_incoming_event(
            Some(Ok(WsMessage::Binary(ignored.get_data().clone().into()))),
            &is_paused,
            &resume_notify,
            &mut state,
        );
        assert!(matches!(step, LoopStep::Continue), "Ignored must continue");
        assert!(
            !is_paused.load(Ordering::Acquire),
            "Ignored must not change pause state"
        );
    }

    struct TestSink {
        sent: Vec<WsMessage>,
        fail_next: bool,
    }

    impl TestSink {
        fn new() -> Self {
            Self {
                sent: Vec::new(),
                fail_next: false,
            }
        }
    }

    impl Sink<WsMessage> for TestSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(self: std::pin::Pin<&mut Self>, item: WsMessage) -> Result<(), Self::Error> {
            let this = self.get_mut();
            if this.fail_next {
                return Err(std::io::Error::other("mock send failure"));
            }
            this.sent.push(item);
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_queue_file_error_on_main_ws_queues_error_message() {
        reset_websocket_client_for_test();
        let mut mock_ws = MockWebsocketClient::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tx_clone = tx.clone();

        let test_uuid = "uuid-123".to_string();
        let uuid_clone = test_uuid.clone();
        mock_ws
            .expect_queue_message()
            .with(eq(uuid_clone), always(), eq(Priority::Highest))
            .times(1)
            .returning(move |_, data, _| {
                let _ = tx_clone.send(data);
            });
        set_websocket_client(Arc::new(mock_ws));

        queue_file_error_on_main_ws(&test_uuid, "boom", FILE_UPLOAD_ERROR);

        let data = rx.try_recv().expect("expected a queued FILE_UPLOAD_ERROR");
        let mut resp = Message::from_data(data);
        assert_eq!(resp.id, FILE_UPLOAD_ERROR);
        assert_eq!(resp.source, "uuid-123");
        assert_eq!(resp.pop_string(), "boom");
    }

    #[test]
    #[serial_test::serial]
    fn test_send_file_error_sends_message() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut sink = TestSink::new();
            send_file_error(&mut sink, "uuid-123", "boom", FILE_DOWNLOAD_ERROR).await;

            assert_eq!(sink.sent.len(), 1);
            let WsMessage::Binary(data) = &sink.sent[0] else {
                panic!("expected a binary message");
            };
            let mut resp = Message::from_data(data.to_vec());
            assert_eq!(resp.id, FILE_DOWNLOAD_ERROR);
            assert_eq!(resp.source, "uuid-123");
            assert_eq!(resp.pop_string(), "boom");
        });
    }

    #[test]
    #[serial_test::serial]
    fn test_send_file_list_error_queues_highest_priority_message() {
        reset_websocket_client_for_test();
        let mut mock_ws = MockWebsocketClient::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tx_clone = tx.clone();

        let test_uuid = "uuid-123".to_string();
        let uuid_clone = test_uuid.clone();
        mock_ws
            .expect_queue_message()
            .with(eq(uuid_clone), always(), eq(Priority::Highest))
            .times(1)
            .returning(move |_, data, _| {
                let _ = tx_clone.send(data);
            });
        set_websocket_client(Arc::new(mock_ws));

        send_file_list_error(&test_uuid, "boom");

        let data = rx.try_recv().expect("expected a queued message");
        let mut resp = Message::from_data(data);
        assert_eq!(resp.id, FILE_LIST_ERROR);
        assert_eq!(resp.source, "uuid-123");
        assert_eq!(resp.pop_string(), "uuid-123");
        assert_eq!(resp.pop_string(), "boom");
    }

    #[test]
    #[serial_test::serial]
    fn test_server_ready_ack_send_failure_queues_file_upload_error() {
        reset_websocket_client_for_test();
        let mut mock_ws = MockWebsocketClient::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tx_clone = tx.clone();

        let test_uuid = "uuid-123".to_string();
        let uuid_clone = test_uuid.clone();
        mock_ws
            .expect_queue_message()
            .with(eq(uuid_clone), always(), eq(Priority::Highest))
            .times(1)
            .returning(move |_, data, _| {
                let _ = tx_clone.send(data);
            });
        set_websocket_client(Arc::new(mock_ws));

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut sink = TestSink::new();
            sink.fail_next = true;
            let ok = send_server_ready_ack(&mut sink, &test_uuid).await;
            assert!(!ok, "ack send failure should report failure");
        });

        let data = rx.try_recv().expect("expected a queued FILE_UPLOAD_ERROR");
        let mut resp = Message::from_data(data);
        assert_eq!(resp.id, FILE_UPLOAD_ERROR);
        assert_eq!(resp.source, "uuid-123");
        let error = resp.pop_string();
        assert!(
            error.starts_with("Failed to send SERVER_READY ack:"),
            "unexpected error payload: {error}"
        );
    }

    #[test]
    fn test_send_file_error_send_failure_does_not_panic() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut sink = TestSink::new();
            sink.fail_next = true;
            send_file_error(&mut sink, "uuid-123", "boom", FILE_UPLOAD_ERROR).await;

            assert!(sink.sent.is_empty());
        });
    }

    struct FailingFinalizeFile {
        fail_flush: bool,
        fail_sync_all: bool,
    }

    impl FinalizeFile for FailingFinalizeFile {
        async fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush {
                Err(std::io::Error::other("mock flush failure"))
            } else {
                Ok(())
            }
        }

        async fn sync_all(&mut self) -> std::io::Result<()> {
            if self.fail_sync_all {
                Err(std::io::Error::other("mock sync failure"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn test_finalize_upload_file_success_keeps_file_and_sends_no_error() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let tmp = TempDir::new().unwrap();
            let full_path = tmp.path().join("upload.bin");
            std::fs::write(&full_path, b"data").unwrap();

            let mut file = FailingFinalizeFile {
                fail_flush: false,
                fail_sync_all: false,
            };
            let mut sink = TestSink::new();

            let ok = finalize_upload_file(&mut file, &full_path, &mut sink, "uuid-123").await;

            assert!(ok);
            assert!(full_path.exists(), "successful finalize keeps the file");
            assert!(sink.sent.is_empty());
        });
    }

    #[test]
    fn test_finalize_upload_file_flush_failure_removes_file_and_sends_error() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let tmp = TempDir::new().unwrap();
            let full_path = tmp.path().join("upload.bin");
            std::fs::write(&full_path, b"data").unwrap();

            let mut file = FailingFinalizeFile {
                fail_flush: true,
                fail_sync_all: false,
            };
            let mut sink = TestSink::new();

            let ok = finalize_upload_file(&mut file, &full_path, &mut sink, "uuid-123").await;

            assert!(!ok);
            assert!(
                !full_path.exists(),
                "partial file should be removed on flush failure"
            );
            assert_eq!(sink.sent.len(), 2);
            let WsMessage::Binary(data) = &sink.sent[0] else {
                panic!("expected a binary message");
            };
            let mut resp = Message::from_data(data.to_vec());
            assert_eq!(resp.id, FILE_UPLOAD_ERROR);
            assert_eq!(resp.source, "uuid-123");
            assert_eq!(resp.pop_string(), "Failed to finalize uploaded file");
            assert!(
                matches!(&sink.sent[1], WsMessage::Close(None)),
                "error message must be followed by a Close frame"
            );
        });
    }

    #[test]
    fn test_finalize_upload_file_sync_all_failure_removes_file_and_sends_error() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let tmp = TempDir::new().unwrap();
            let full_path = tmp.path().join("upload.bin");
            std::fs::write(&full_path, b"data").unwrap();

            let mut file = FailingFinalizeFile {
                fail_flush: false,
                fail_sync_all: true,
            };
            let mut sink = TestSink::new();

            let ok = finalize_upload_file(&mut file, &full_path, &mut sink, "uuid-123").await;

            assert!(!ok);
            assert!(
                !full_path.exists(),
                "partial file should be removed on sync failure"
            );
            assert_eq!(sink.sent.len(), 2);
            let WsMessage::Binary(data) = &sink.sent[0] else {
                panic!("expected a binary message");
            };
            let mut resp = Message::from_data(data.to_vec());
            assert_eq!(resp.id, FILE_UPLOAD_ERROR);
            assert_eq!(resp.source, "uuid-123");
            assert_eq!(resp.pop_string(), "Failed to finalize uploaded file");
            assert!(
                matches!(&sink.sent[1], WsMessage::Close(None)),
                "error message must be followed by a Close frame"
            );
        });
    }

    #[test]
    fn test_remove_partial_file_logs_warning_when_removal_fails() {
        let tmp = TempDir::new().unwrap();
        // fs::remove_file on a non-existent path fails (NotFound), so the
        // warning branch is exercised.
        let missing = tmp.path().join("does-not-exist.bin");
        let logs = capture_logs(|| {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(remove_partial_file(&missing));
        });
        assert!(
            logs.contains("Failed to remove partial file"),
            "expected a warning for the failed removal, got: {logs}"
        );
    }

    #[test]
    fn test_remove_partial_file_removes_existing_file_without_warning() {
        let tmp = TempDir::new().unwrap();
        let full_path = tmp.path().join("upload.bin");
        std::fs::write(&full_path, b"data").unwrap();
        let logs = capture_logs(|| {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(remove_partial_file(&full_path));
        });
        assert!(!full_path.exists(), "existing file should be removed");
        assert!(
            !logs.contains("Failed to remove partial file"),
            "no warning expected on successful removal, got: {logs}"
        );
    }

    #[test]
    fn test_send_upload_complete_sends_complete_message() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut sink = TestSink::new();
            send_upload_complete(&mut sink, "uuid-123").await;

            assert_eq!(sink.sent.len(), 1);
            let WsMessage::Binary(data) = &sink.sent[0] else {
                panic!("expected a binary message");
            };
            let resp = Message::from_data(data.to_vec());
            assert_eq!(resp.id, FILE_UPLOAD_COMPLETE);
            assert_eq!(resp.source, "uuid-123");
        });
    }

    #[test]
    fn test_send_upload_complete_logs_warning_when_send_fails() {
        let logs = capture_logs(|| {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let mut sink = TestSink::new();
                sink.fail_next = true;
                send_upload_complete(&mut sink, "uuid-123").await;
            });
        });
        assert!(
            logs.contains("Failed to send FILE_UPLOAD_COMPLETE"),
            "expected a warning for the failed send, got: {logs}"
        );
    }

    #[test]
    fn test_send_upload_close_sends_close_frame() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut sink = TestSink::new();
            send_upload_close(&mut sink).await;

            assert_eq!(sink.sent.len(), 1);
            assert!(
                matches!(&sink.sent[0], WsMessage::Close(None)),
                "expected a Close frame"
            );
        });
    }

    #[test]
    fn test_send_upload_close_logs_warning_when_send_fails() {
        let logs = capture_logs(|| {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let mut sink = TestSink::new();
                sink.fail_next = true;
                send_upload_close(&mut sink).await;
            });
        });
        assert!(
            logs.contains("Failed to send Close frame"),
            "expected a warning for the failed send, got: {logs}"
        );
    }

    #[test]
    fn lookup_job_working_directory_returns_dir_for_submitted_job() {
        let _guard = TEST_MUTEX.lock().unwrap();
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_send_db_request().times(1).returning(|_| {
            let resp = make_job_lookup_response(false, "/data/workdir");
            Box::pin(async move { Ok(resp) })
        });
        set_websocket_client(Arc::new(mock));

        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = rt.block_on(async { lookup_job_working_directory(22).await });

        match dir {
            Ok(dir) => assert_eq!(dir, "/data/workdir"),
            Err(err) => panic!("expected working directory, got: {}", err.client_message()),
        }
    }

    #[test]
    fn lookup_job_working_directory_rejects_submitting_job() {
        let _guard = TEST_MUTEX.lock().unwrap();
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_send_db_request().times(1).returning(|_| {
            let resp = make_job_lookup_response(true, "/data/workdir");
            Box::pin(async move { Ok(resp) })
        });
        set_websocket_client(Arc::new(mock));

        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(async { lookup_job_working_directory(22).await })
            .unwrap_err();

        assert!(matches!(err, JobLookupError::NotSubmitted));
        assert_eq!(err.client_message(), "Job is not submitted");
    }

    #[test]
    fn lookup_job_working_directory_reports_missing_job() {
        let _guard = TEST_MUTEX.lock().unwrap();
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_send_db_request().times(1).returning(|_| {
            let mut resp = Message::new(DB_RESPONSE, Priority::Highest, "database");
            resp.push_uint(0);
            Box::pin(async move { Ok(resp) })
        });
        set_websocket_client(Arc::new(mock));

        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(async { lookup_job_working_directory(22).await })
            .unwrap_err();

        assert!(matches!(err, JobLookupError::NotFound));
        assert_eq!(err.client_message(), "Job does not exist");
    }

    #[test]
    fn lookup_job_working_directory_maps_db_error() {
        let _guard = TEST_MUTEX.lock().unwrap();
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_send_db_request().times(1).returning(|_| {
            Box::pin(async move {
                Err(Box::new(std::io::Error::other("db connection failed"))
                    as Box<dyn std::error::Error + Send + Sync>)
            })
        });
        set_websocket_client(Arc::new(mock));

        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(async { lookup_job_working_directory(22).await })
            .unwrap_err();

        assert!(matches!(err, JobLookupError::Database(_)));
        assert_eq!(err.client_message(), "Database error: db connection failed");
    }

    #[test]
    fn log_job_lookup_error_warns_for_not_submitted() {
        let logs = capture_logs(|| {
            log_job_lookup_error("handle_file_download", 22, &JobLookupError::NotSubmitted);
        });
        assert!(
            logs.contains("handle_file_download: Job is not submitted, sending error"),
            "expected NotSubmitted warning, got: {logs}"
        );
    }

    #[test]
    fn log_job_lookup_error_warns_for_not_found() {
        let logs = capture_logs(|| {
            log_job_lookup_error("handle_file_download", 22, &JobLookupError::NotFound);
        });
        assert!(
            logs.contains("handle_file_download: Job 22 not found in database"),
            "expected NotFound warning, got: {logs}"
        );
    }

    #[test]
    fn log_job_lookup_error_warns_for_database_error() {
        let logs = capture_logs(|| {
            log_job_lookup_error(
                "handle_file_download",
                22,
                &JobLookupError::Database("db connection failed".to_string()),
            );
        });
        assert!(
            logs.contains("handle_file_download: Database error for job 22: db connection failed"),
            "expected Database warning, got: {logs}"
        );
    }

    #[tokio::test]
    async fn test_send_file_error_sends_file_download_error() {
        let server = WebsocketServerFixture::new().await;
        let url = format!("ws://127.0.0.1:{}/ws/", server.port);
        let request = build_file_ws_request(&url, "test-token").unwrap();
        let (ws_stream, _) = connect_async(request).await.unwrap();
        let (mut ws_sender, _ws_receiver) = ws_stream.split();

        let test_uuid = "test-uuid-download-error";
        send_file_error(
            &mut ws_sender,
            test_uuid,
            "Exception reading file",
            FILE_DOWNLOAD_ERROR,
        )
        .await;

        let mut server = server;
        let response = tokio::time::timeout(Duration::from_secs(2), server.msg_rx.recv())
            .await
            .expect("Timeout waiting for FILE_DOWNLOAD_ERROR")
            .expect("No response");

        assert_eq!(response.id, FILE_DOWNLOAD_ERROR);
        let mut response_msg = response;
        assert_eq!(response_msg.pop_string(), "Exception reading file");
        assert_eq!(response_msg.source, test_uuid);
    }

    #[tokio::test]
    async fn test_wait_for_server_ready_returns_handshake() {
        let server = WebsocketServerFixture::new().await;
        let url = format!("ws://127.0.0.1:{}/ws/", server.port);
        let request = build_file_ws_request(&url, "test-token").unwrap();
        let (ws_stream, _) = connect_async(request).await.unwrap();
        let (_ws_sender, mut ws_receiver) = ws_stream.split();

        let msg = wait_for_server_ready(&mut ws_receiver)
            .await
            .expect("Expected SERVER_READY handshake");
        assert_eq!(msg.id, SERVER_READY);
    }

    #[tokio::test]
    async fn wait_for_server_ready_times_out_when_server_never_sends_ready() {
        set_server_ready_timeout_for_test(Some(Duration::from_millis(50)));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ws_stream = accept_async(stream).await.unwrap();
            // Never send SERVER_READY; hold the connection open past the timeout.
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let url = format!("ws://127.0.0.1:{port}/ws/");
        let request = build_file_ws_request(&url, "test-token").unwrap();
        let (ws_stream, _) = connect_async(request).await.unwrap();
        let (_ws_sender, mut ws_receiver) = ws_stream.split();

        let result = wait_for_server_ready(&mut ws_receiver).await;
        assert!(
            result.is_none(),
            "Expected None when SERVER_READY times out"
        );

        server_handle.await.unwrap();
        set_server_ready_timeout_for_test(None);
    }

    #[tokio::test]
    async fn test_connect_file_ws_returns_sender_receiver_on_success() {
        let server = WebsocketServerFixture::new().await;
        let url = format!("ws://127.0.0.1:{}/ws/", server.port);

        let result = connect_file_ws(&url, "test-uuid", "", "test").await;
        assert!(result.is_some(), "Expected successful file WS connection");
    }

    #[tokio::test]
    async fn test_connect_file_ws_returns_none_on_invalid_endpoint() {
        let result = connect_file_ws("not-a-websocket-url", "test-uuid", "", "test").await;
        assert!(result.is_none(), "Expected None for invalid endpoint");
    }

    #[tokio::test]
    async fn connect_file_ws_returns_none_when_server_ready_not_received() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_stream = accept_async(stream).await.unwrap();
            // Send a non-SERVER_READY message so wait_for_server_ready returns None.
            let wrong = Message::new(UPLOAD_FILE, Priority::Highest, "test");
            ws_stream
                .send(WsMessage::Binary(wrong.get_data().clone().into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        let url = format!("ws://127.0.0.1:{port}/ws/");
        let result = connect_file_ws(&url, "test-uuid", "", "file upload").await;
        assert!(
            result.is_none(),
            "connect_file_ws should return None when SERVER_READY is not received"
        );

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn connect_file_ws_returns_none_on_readiness_failure_variants() {
        set_server_ready_timeout_for_test(Some(Duration::from_millis(50)));
        for behaviour in [
            ServerReadyBehaviour::InvalidMessageId,
            ServerReadyBehaviour::NonBinary,
            ServerReadyBehaviour::PeerEof,
            ServerReadyBehaviour::TransportReset,
            ServerReadyBehaviour::Withheld,
        ] {
            let config = WebsocketServerConfig {
                server_ready: behaviour,
                close_handshake: CloseHandshakeBehaviour::Acknowledge,
                drop_after_n_incoming: None,
            };
            let mut server = WebsocketServerFixture::with_config(config).await;
            let url = format!("ws://127.0.0.1:{}/ws/", server.port);
            let result = connect_file_ws(&url, "test-uuid", "", "file upload").await;
            assert!(
                result.is_none(),
                "connect_file_ws must return None for readiness behaviour {behaviour:?}"
            );
            server.stop().await;
        }
        set_server_ready_timeout_for_test(None);
    }

    #[tokio::test]
    async fn connect_file_ws_raw_returns_none_when_connect_times_out() {
        set_file_ws_connect_timeout_for_test(Some(Duration::from_millis(50)));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_handle = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            // Accept the TCP connection but stall the WebSocket handshake so
            // connect_async never completes, forcing the connect timeout.
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let url = format!("ws://127.0.0.1:{port}/ws/");
        let result = connect_file_ws_raw(&url, "test-uuid", "", "file upload").await;
        assert!(
            result.is_none(),
            "connect_file_ws_raw should return None when the connect times out"
        );

        server_handle.await.unwrap();
        set_file_ws_connect_timeout_for_test(None);
    }

    #[tokio::test]
    async fn validate_server_ready_rejects_text_frame() {
        let config = WebsocketServerConfig {
            server_ready: ServerReadyBehaviour::NonBinary,
            close_handshake: CloseHandshakeBehaviour::Acknowledge,
            drop_after_n_incoming: None,
        };
        let mut server = WebsocketServerFixture::with_config(config).await;
        let url = format!("ws://127.0.0.1:{}/ws/", server.port);
        let (_, mut ws_receiver) = connect_file_ws_raw(&url, "test-uuid", "", "file download")
            .await
            .expect("expected connection to succeed");

        let Err(err) = validate_server_ready(&mut ws_receiver).await else {
            panic!("text frame must be rejected");
        };
        assert_eq!(err, "expected binary SERVER_READY, got unexpected frame");

        server.stop().await;
    }

    #[tokio::test]
    async fn validate_server_ready_reports_connection_closed() {
        let mut server = WebsocketServerFixture::new().await;
        let url = format!("ws://127.0.0.1:{}/ws/", server.port);
        let (_, mut ws_receiver) = connect_file_ws_raw(&url, "test-uuid", "", "file download")
            .await
            .expect("expected connection to succeed");

        // Peer closes the connection during the handshake: send a Close frame,
        // then drain the receive half until EOF (None) so the subsequent
        // readiness read observes a closed connection.
        server.send_peer_close().await;
        while ws_receiver.next().await.is_some() {}

        let Err(err) = validate_server_ready(&mut ws_receiver).await else {
            panic!("closed connection must be reported");
        };
        assert_eq!(err, "server closed connection before sending SERVER_READY");

        server.stop().await;
    }

    #[test]
    fn test_collect_dir_entry_regular_file() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        std::fs::write(tmp.path().join("data.txt"), "hello").unwrap();

        let entries = collect_entries(tmp.path());
        assert_eq!(entries.len(), 1);
        let (relative, is_dir, size) =
            run_collect(entries.into_iter().next().unwrap(), &wd).unwrap();
        assert_eq!(relative, "data.txt");
        assert!(!is_dir, "regular file should not be flagged as a directory");
        assert_eq!(size, 5);
    }

    #[test]
    fn test_collect_dir_entry_metadata_failure_returns_none() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        let file = tmp.path().join("data.txt");
        std::fs::write(&file, "hello").unwrap();

        let entries = collect_entries(tmp.path());
        assert_eq!(entries.len(), 1);
        let entry = entries.into_iter().next().unwrap();
        std::fs::remove_file(&file).unwrap();

        assert!(
            run_collect(entry, &wd).is_none(),
            "entry whose metadata read fails should be skipped"
        );
    }

    #[test]
    fn test_collect_dir_entry_directory() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        std::fs::create_dir(tmp.path().join("subdir")).unwrap();

        let entries = collect_entries(tmp.path());
        assert_eq!(entries.len(), 1);
        let (relative, is_dir, size) =
            run_collect(entries.into_iter().next().unwrap(), &wd).unwrap();
        assert_eq!(relative, "subdir");
        assert!(is_dir, "directory entry should be flagged as a directory");
        assert_eq!(size, 0, "directory entry size should be zero");
    }

    #[test]
    fn test_collect_dir_entry_skips_symlink() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        std::fs::write(tmp.path().join("target.txt"), "data").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path().join("target.txt"), tmp.path().join("link")).unwrap();

        let entries = collect_entries(tmp.path());
        let symlink = entries
            .into_iter()
            .find(|e| e.file_name().to_string_lossy() == "link")
            .unwrap();
        assert!(
            run_collect(symlink, &wd).is_none(),
            "symlink entries should be skipped (DirEntry::metadata does not follow symlinks)"
        );
    }

    #[test]
    fn test_collect_dir_entry_strip_prefix_fallback() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("data.txt"), "x").unwrap();

        let entries = collect_entries(tmp.path());
        let entry_path = entries[0].path();
        // working_directory is not a prefix of the entry path -> full path returned
        let (relative, _, _) = run_collect(
            entries.into_iter().next().unwrap(),
            "/unrelated/working/dir",
        )
        .unwrap();
        assert_eq!(relative, entry_path.to_string_lossy());
    }

    #[test]
    fn test_recursive_file_list_handler_pushes_subdirectory() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().to_str().unwrap().to_string();
        std::fs::create_dir(tmp.path().join("subdir")).unwrap();

        let entries = collect_entries(tmp.path());
        assert_eq!(entries.len(), 1);
        let entry = entries.into_iter().next().unwrap();

        let mut file_list = Vec::new();
        let mut stack = Vec::new();
        let mut handler = RecursiveFileListHandler {
            file_list: &mut file_list,
            stack: &mut stack,
            working_directory: &wd,
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(handler.handle(entry));

        assert_eq!(stack, vec![tmp.path().join("subdir")]);
        assert_eq!(file_list.len(), 1);
        assert_eq!(file_list[0].0, "subdir");
        assert!(
            file_list[0].1,
            "subdirectory should be flagged as a directory"
        );
    }

    // ---------------------------------------------------------------
    // Per-transfer download supervisor smoke tests (task-2).
    // Exercise the supervisor's seam and authoritative-result selection
    // without relying on a real WebSocket. Task-4 will add full lifecycle
    // regression coverage using the task-3 fixture.
    // ---------------------------------------------------------------

    #[test]
    fn graceful_close_timeout_defaults_to_five_seconds() {
        set_graceful_close_timeout_for_test(None);
        assert_eq!(
            graceful_close_timeout(),
            Duration::from_secs(GRACEFUL_CLOSE_TIMEOUT_SECS)
        );
    }

    #[test]
    fn graceful_close_timeout_override_is_honoured() {
        set_graceful_close_timeout_for_test(Some(Duration::from_millis(50)));
        assert_eq!(
            graceful_close_timeout(),
            Duration::from_millis(50),
            "override seam must allow tests to exercise forced release deterministically"
        );
        set_graceful_close_timeout_for_test(None);
        assert_eq!(
            graceful_close_timeout(),
            Duration::from_secs(GRACEFUL_CLOSE_TIMEOUT_SECS),
            "production default must be restored when override is cleared"
        );
    }

    #[test]
    fn transfer_state_preserves_primary_error_over_later_peer_terminal() {
        let mut state = TransferState::new(1024);
        let primary = state.primary("chunk send failed");
        assert!(matches!(primary, AuthoritativeResult::PrimaryError(_)));

        let peer = state.peer_terminal("peer Close".to_string());
        assert!(
            matches!(peer, AuthoritativeResult::PrimaryError(_)),
            "primary error must not be overwritten by a later peer terminal event"
        );
        assert!(matches!(
            state.authoritative(),
            AuthoritativeResult::PrimaryError(_)
        ));
    }

    #[test]
    fn transfer_state_records_bytes_only_after_set_authoritative_with_clean_eof() {
        let mut state = TransferState::new(8);
        state.transmitted_bytes = 8;
        state.set_authoritative(AuthoritativeResult::CleanEof);
        assert_eq!(state.total_bytes(), 8);
        assert!(matches!(
            state.authoritative(),
            AuthoritativeResult::CleanEof
        ));
    }

    #[test]
    fn transfer_state_rejects_clean_eof_with_size_mismatch() {
        let mut state = TransferState::new(8);
        state.transmitted_bytes = 4;
        // The supervisor's reading-phase branch selects a PrimaryError when the
        // zero-byte read arrives before transmitted_bytes == expected_size.
        // This unit test only asserts that the state still surfaces a
        // non-CleanEof outcome via `authoritative()` after the supervisor
        // sets it; the actual selection happens in the supervisor.
        state.set_authoritative(AuthoritativeResult::PrimaryError(
            "unexpected EOF: transmitted 4 of 8 bytes".to_string(),
        ));
        assert!(!matches!(
            state.authoritative(),
            AuthoritativeResult::CleanEof
        ));
    }

    #[test]
    fn transfer_state_lets_primary_error_replace_pending() {
        let mut state = TransferState::new(8);
        state.set_authoritative(AuthoritativeResult::Pending);
        // Pending is overwritten by any terminal variant.
        state.set_authoritative(AuthoritativeResult::CleanEof);
        assert!(matches!(
            state.authoritative(),
            AuthoritativeResult::CleanEof
        ));
    }

    #[test]
    fn transfer_state_preserves_primary_error_over_later_non_primary_result() {
        let mut state = TransferState::new(8);
        state.set_authoritative(AuthoritativeResult::PrimaryError(
            "chunk send failed".to_string(),
        ));
        // A later non-primary result must not overwrite the already-selected
        // primary error (the guard in set_authoritative short-circuits here).
        state.set_authoritative(AuthoritativeResult::CleanEof);
        assert!(matches!(
            state.authoritative(),
            AuthoritativeResult::PrimaryError(_)
        ));
    }

    #[test]
    fn into_outcome_maps_pending_to_peer_terminal_fallback() {
        let outcome = AuthoritativeResult::Pending.into_outcome();
        assert_eq!(
            outcome,
            TransferOutcome::PeerTerminal("exited without result".to_string())
        );
    }

    // ---------------------------------------------------------------
    // Reading-phase branch coverage requested during review of the
    // TransferContext refactor. Each test drives `run_reading_phase` /
    // `run_transfer_loop` directly against a real WebSocket fixture so the
    // specific branch is exercised deterministically.
    // ---------------------------------------------------------------

    /// Connect a client to the fixture and consume the `SERVER_READY`
    /// handshake so it cannot be misread as a transfer control frame.
    async fn connect_reading_phase_client(
        server: &WebsocketServerFixture,
    ) -> (WsSender, WsReceiver) {
        let url = format!("ws://127.0.0.1:{}/ws/", server.port);
        let request = build_file_ws_request(&url, "test-token").unwrap();
        let (ws_stream, _) = connect_async(request).await.unwrap();
        let (ws_sender, mut ws_receiver) = ws_stream.split();
        let _ = tokio::time::timeout(Duration::from_secs(2), ws_receiver.next()).await;
        (ws_sender, ws_receiver)
    }

    /// Create a FIFO whose reads block until data is written, keeping the
    /// reading phase's select alive so an injected control frame wins the
    /// biased incoming branch deterministically.
    async fn make_blocking_fifo(dir: &Path) -> (File, std::fs::File) {
        let fifo_path = dir.join("blocking.bin");
        let c_path = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path and `0o600` is a
        // valid mode; mkfifo only creates the node and cannot alias memory.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");
        let writer_path = fifo_path.clone();
        let writer_task = tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new().write(true).open(&writer_path)
        });
        let reader = File::open(&fifo_path).await.unwrap();
        let writer = writer_task.await.unwrap().unwrap();
        (reader, writer)
    }

    #[tokio::test]
    async fn reading_phase_handles_pause_during_select() {
        let server = WebsocketServerFixture::new().await;
        let (mut ws_sender, mut ws_receiver) = connect_reading_phase_client(&server).await;

        let tmp = TempDir::new().unwrap();
        let (mut file, _writer) = make_blocking_fifo(tmp.path()).await;
        let mut buffer = vec![0u8; DOWNLOAD_CHUNK_SIZE];
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let uuid = "test-uuid-pause-select";

        let mut ctx = TransferContext {
            ws_sender: &mut ws_sender,
            ws_receiver: &mut ws_receiver,
            file: &mut file,
            buffer: &mut buffer,
            is_paused: &is_paused,
            resume_notify: &resume_notify,
            uuid,
        };
        let mut state = TransferState::new(1024);

        // Queue the Pause before entering the phase. It is still in transit
        // through the fixture when `drain_pending_incoming` runs, so the
        // FIFO-blocked select's biased incoming branch handles it.
        let server = server;
        let pause_msg = Message::new(PAUSE_FILE_CHUNK_STREAM, Priority::Highest, uuid);
        server.msg_tx.send(pause_msg.get_data().clone()).unwrap();

        let step = run_reading_phase(&mut ctx, &mut state).await;
        assert!(matches!(step, LoopStep::Continue));
        assert!(
            is_paused.load(Ordering::Acquire),
            "a Pause arriving during the reading phase must set the paused flag"
        );
    }

    #[tokio::test]
    async fn reading_phase_handles_resume_during_select() {
        use futures_util::FutureExt;

        let server = WebsocketServerFixture::new().await;
        let (mut ws_sender, mut ws_receiver) = connect_reading_phase_client(&server).await;

        let tmp = TempDir::new().unwrap();
        let (mut file, _writer) = make_blocking_fifo(tmp.path()).await;
        let mut buffer = vec![0u8; DOWNLOAD_CHUNK_SIZE];
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let uuid = "test-uuid-resume-select";

        let notified = Box::pin(resume_notify.notified());

        let mut ctx = TransferContext {
            ws_sender: &mut ws_sender,
            ws_receiver: &mut ws_receiver,
            file: &mut file,
            buffer: &mut buffer,
            is_paused: &is_paused,
            resume_notify: &resume_notify,
            uuid,
        };
        let mut state = TransferState::new(1024);

        let server = server;
        let resume_msg = Message::new(RESUME_FILE_CHUNK_STREAM, Priority::Highest, uuid);
        server.msg_tx.send(resume_msg.get_data().clone()).unwrap();

        let step = run_reading_phase(&mut ctx, &mut state).await;
        assert!(matches!(step, LoopStep::Continue));
        assert!(!is_paused.load(Ordering::Acquire));
        assert!(
            notified.now_or_never().is_some(),
            "a Resume arriving during the reading phase must notify the resume waiter"
        );
    }

    #[test]
    fn transfer_loop_reports_size_mismatch_on_short_file() {
        let logs = capture_logs(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let server = WebsocketServerFixture::new().await;
                let (mut ws_sender, mut ws_receiver) = connect_reading_phase_client(&server).await;

                let tmp = TempDir::new().unwrap();
                let file_path = tmp.path().join("short.bin");
                std::fs::write(&file_path, vec![0u8; 4]).unwrap();
                let mut file = File::open(&file_path).await.unwrap();
                let mut buffer = vec![0u8; DOWNLOAD_CHUNK_SIZE];
                let is_paused = Arc::new(AtomicBool::new(false));
                let resume_notify = Arc::new(Notify::new());
                let uuid = "test-uuid-size-mismatch";

                let mut ctx = TransferContext {
                    ws_sender: &mut ws_sender,
                    ws_receiver: &mut ws_receiver,
                    file: &mut file,
                    buffer: &mut buffer,
                    is_paused: &is_paused,
                    resume_notify: &resume_notify,
                    uuid,
                };

                let state = run_transfer_loop(&mut ctx, 8).await;
                assert!(
                    matches!(
                        state.authoritative(),
                        AuthoritativeResult::PrimaryError(msg)
                            if msg.contains("unexpected EOF: transmitted 4 of 8 bytes")
                    ),
                    "expected size-mismatch primary error, got {:?}",
                    state.authoritative()
                );

                let mut server = server;
                let first = tokio::time::timeout(Duration::from_secs(2), server.msg_rx.recv())
                    .await
                    .expect("timeout waiting for FILE_CHUNK")
                    .expect("no FILE_CHUNK");
                assert_eq!(first.id, FILE_CHUNK);

                let err = tokio::time::timeout(Duration::from_secs(2), server.msg_rx.recv())
                    .await
                    .expect("timeout waiting for FILE_DOWNLOAD_ERROR")
                    .expect("no FILE_DOWNLOAD_ERROR");
                assert_eq!(err.id, FILE_DOWNLOAD_ERROR);
                let mut err_msg = err;
                assert_eq!(
                    err_msg.pop_string(),
                    "File size mismatch: expected 8, got 4"
                );
                assert_eq!(err_msg.source, uuid);
            });
        });
        assert!(
            logs.contains("File size mismatch: expected 8 bytes, got 4 bytes"),
            "expected size-mismatch warning, got: {logs}"
        );
    }

    #[tokio::test]
    async fn reading_phase_reports_file_read_error() {
        let server = WebsocketServerFixture::new().await;
        let (mut ws_sender, mut ws_receiver) = connect_reading_phase_client(&server).await;

        // Opening a directory succeeds on Linux; the subsequent read fails
        // with EISDIR, exercising the read-error branch deterministically.
        let tmp = TempDir::new().unwrap();
        let mut file = File::open(tmp.path()).await.unwrap();
        let mut buffer = vec![0u8; DOWNLOAD_CHUNK_SIZE];
        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());
        let uuid = "test-uuid-read-error";

        let mut ctx = TransferContext {
            ws_sender: &mut ws_sender,
            ws_receiver: &mut ws_receiver,
            file: &mut file,
            buffer: &mut buffer,
            is_paused: &is_paused,
            resume_notify: &resume_notify,
            uuid,
        };
        let mut state = TransferState::new(1024);

        let step = run_reading_phase(&mut ctx, &mut state).await;
        assert!(
            matches!(
                step,
                LoopStep::Finish(AuthoritativeResult::PrimaryError(msg)) if msg == "file read failed"
            ),
            "expected file-read-failed primary error"
        );

        let mut server = server;
        let err = tokio::time::timeout(Duration::from_secs(2), server.msg_rx.recv())
            .await
            .expect("timeout waiting for FILE_DOWNLOAD_ERROR")
            .expect("no FILE_DOWNLOAD_ERROR");
        assert_eq!(err.id, FILE_DOWNLOAD_ERROR);
        let mut err_msg = err;
        assert_eq!(err_msg.pop_string(), "Exception reading file");
        assert_eq!(err_msg.source, uuid);
    }

    #[tokio::test]
    #[should_panic(expected = "pending chunk present when Sending phase runs")]
    async fn sending_phase_without_pending_chunk_panics() {
        let server = WebsocketServerFixture::new().await;
        let (mut ws_sender, mut ws_receiver) = connect_reading_phase_client(&server).await;

        let is_paused = Arc::new(AtomicBool::new(false));
        let resume_notify = Arc::new(Notify::new());

        // A pending chunk is always present when the Sending phase runs; calling
        // run_sending_phase without one is a programming error and must panic.
        let mut state = TransferState::new(64);

        run_sending_phase(
            &mut ws_sender,
            &mut ws_receiver,
            &is_paused,
            &resume_notify,
            &mut state,
        )
        .await;
    }
}
