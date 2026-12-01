use crate::bundle_manager::{resolve_working_directory, BundleManager};
use crate::config::read_client_config;
use crate::db::{self, job, jobstatus};
use crate::messaging::{
    Message, Priority, CANCELLED, COMPLETED, DELETED, ERROR, JOB_COMPLETION_SOURCE, SUBMITTED,
    SYSTEM_SOURCE, UPDATE_JOB,
};
use crate::websocket::get_websocket_client;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use tar::Builder;
use tracing::{debug, error, info, trace, warn};

use tokio::sync::Mutex as TokioMutex;
use walkdir::WalkDir;

static SUBMIT_MUTEX: std::sync::LazyLock<TokioMutex<()>> =
    std::sync::LazyLock::new(|| TokioMutex::new(()));

pub const MAX_SUBMIT_COUNT: i32 = 60;

fn saturating_increment_submit_count(count: i32) -> i32 {
    count.saturating_add(1)
}

pub const ARCHIVE_FILE_NAME: &str = "archive.tar.gz";

pub const MAX_ARCHIVE_SIZE_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB

struct ArchiveSizeLimiter<W> {
    inner: W,
    written: u64,
    max: u64,
}

impl<W: Write> Write for ArchiveSizeLimiter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written = self.written.saturating_add(n as u64);
        if self.written > self.max {
            return Err(std::io::Error::other(format!(
                "archive size limit of {} bytes exceeded (wrote {} bytes)",
                self.max, self.written
            )));
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn status_to_i32(status: u32) -> i32 {
    i32::try_from(status).unwrap_or(i32::MAX)
}

fn state_to_u32(state: i32) -> u32 {
    u32::try_from(state).unwrap_or(u32::MAX)
}

fn get_default_job_details() -> Value {
    json!({
        "cluster": read_client_config()["cluster"]
    })
}

fn cap_scheduler_id(scheduler_id: u64) -> i64 {
    i64::try_from(scheduler_id).unwrap_or(i64::MAX)
}

fn cap_job_id_for_wire(job_id: i64) -> u32 {
    u32::try_from(job_id).unwrap_or_else(|_| {
        warn!(
            "queue_job_update: job id {} truncated to u32::MAX for wire format",
            job_id
        );
        u32::MAX
    })
}

fn queue_job_update(job_id: i64, source: &str, status: u32, message: &str) {
    let ws = get_websocket_client();
    let mut result = Message::new(UPDATE_JOB, Priority::Medium, &job_id.to_string());
    let wire_job_id = cap_job_id_for_wire(job_id);
    result.push_uint(wire_job_id);
    result.push_string(source);
    result.push_uint(status);
    result.push_string(message);
    ws.queue_message(
        job_id.to_string(),
        result.get_data().clone(),
        Priority::Medium,
    );
}

fn capped_status_from_json(json_status: &Value) -> u32 {
    u32::try_from(json_status.as_u64().unwrap_or(0)).unwrap_or(u32::MAX)
}

fn get_job_details(job: &job::Model) -> Value {
    let mut details = get_default_job_details();
    details["job_id"] = json!(job.job_id);
    details["scheduler_id"] = json!(job.scheduler_id);
    details
}

async fn save_job_or_abort(job_model: job::Model, context: &str) -> Option<job::Model> {
    match db::save_job(job_model).await {
        Ok(j) => Some(j),
        Err(e) => {
            error!("Failed to save job {}: {}", context, e);
            None
        }
    }
}

pub fn handle_job_submit(mut msg: Message) {
    let job_id = i64::from(msg.pop_uint());
    let bundle_hash = msg.pop_string();
    let params = msg.pop_string();

    debug!(
        "handle_job_submit: job_id={}, bundle_hash={}, params_len={}",
        job_id,
        bundle_hash,
        params.len()
    );

    tokio::spawn(async move {
        let ws = get_websocket_client();
        if ws.is_connection_closed() || !ws.is_server_ready() {
            debug!(
                "Skipping job submit for job {} - server not ready (connected={}, ready={})",
                job_id,
                !ws.is_connection_closed(),
                ws.is_server_ready()
            );
            return;
        }
        debug!("handle_job_submit: WebSocket ready for job {}", job_id);

        let mut job_model;

        let mut details = get_default_job_details();
        {
            let _lock = SUBMIT_MUTEX.lock().await;
            job_model = match get_or_create_job_or_abort(job_id, "handle_job_submit").await {
                Some(j) => j,
                None => return,
            };

            if job_model.submitting {
                job_model.submitting_count =
                    saturating_increment_submit_count(job_model.submitting_count);
                if job_model.submitting_count >= MAX_SUBMIT_COUNT {
                    warn!("Job with ID {} took too long to submit - assuming it's failed and trying again...", job_id);
                    job_model.submitting_count = 0;
                    job_model.job_id = Some(0);
                } else {
                    debug!("Job with ID {} is being submitted, nothing to do", job_id);
                    if let Err(e) = db::save_job(job_model).await {
                        error!("Failed to save job {} during submit: {}", job_id, e);
                    }
                    return;
                }
            }

            if job_id != 0 && job_model.job_id == Some(job_id) {
                debug!(
                    "Job with ID {} has already been submitted, checking status...",
                    job_id
                );
                tokio::spawn(check_job_status(job_model, true));
                return;
            }

            info!("Submitting new job with ui id {}", job_id);
            details["job_id"] = json!(job_id);

            job_model.job_id = Some(job_id);
            job_model.bundle_hash = bundle_hash.clone();
            job_model.submitting = true;
            job_model.working_directory = String::new();
            job_model = match save_job_or_abort(job_model, "during submit").await {
                Some(j) => j,
                None => return,
            };
        }

        debug!(
            "handle_job_submit: submitting job_id={} with bundle_hash={}",
            job_id, bundle_hash
        );
        debug!(
            "handle_job_submit: resolving working directory for ui job id {} via bundle {}",
            job_id, bundle_hash
        );
        let working_dir =
            resolve_working_directory(&bundle_hash, details.clone(), "", "handle_job_submit").await;
        debug!(
            "handle_job_submit: resolved working directory for ui job id {}: {}",
            job_id, working_dir
        );
        job_model.working_directory = working_dir;
        job_model = match save_job_or_abort(job_model, "working directory").await {
            Some(j) => j,
            None => return,
        };

        debug!(
            "handle_job_submit: calling bundle submit for ui job id {} through bundle {}",
            job_id, bundle_hash
        );
        let bundle_hash_clone = bundle_hash.clone();
        let details_clone = details.clone();
        let params_clone = params.clone();
        let scheduler_id = tokio::task::spawn_blocking(move || {
            BundleManager::singleton().run_bundle_uint64(
                "submit",
                &bundle_hash_clone,
                &details_clone,
                &params_clone,
            )
        })
        .await
        .unwrap_or_else(|e| {
            error!("handle_job_submit: spawn_blocking error: {}", e);
            0u64
        });
        debug!(
            "handle_job_submit: bundle submit returned scheduler id {} for ui job id {}",
            scheduler_id, job_id
        );

        job_model.scheduler_id = Some(cap_scheduler_id(scheduler_id));

        if scheduler_id == 0 {
            warn!("Job with UI ID {} could not be submitted", job_id);
            if let Err(e) = db::delete_job(job_model.id).await {
                error!(
                    "handle_job_submit: failed to delete job {} after submit failure: {}",
                    job_id, e
                );
            }

            queue_job_update(
                job_id,
                SYSTEM_SOURCE,
                ERROR,
                "Unable to submit job. Please check the logs as to why.",
            );
            queue_job_update(
                job_id,
                JOB_COMPLETION_SOURCE,
                ERROR,
                "Unable to submit job. Please check the logs as to why.",
            );
        } else {
            job_model.submitting = false;
            job_model.running = true;
            if let Err(e) = db::save_job(job_model).await {
                error!("Failed to save job {} after submit: {}", job_id, e);
            }

            info!(
                "Successfully submitted job with UI ID {}, got scheduler id {}",
                job_id, scheduler_id
            );

            queue_job_update(
                job_id,
                SYSTEM_SOURCE,
                SUBMITTED,
                "Job submitted successfully",
            );
        }
    });
}

fn is_terminal_status(status: u32) -> bool {
    matches!(status, COMPLETED | CANCELLED | DELETED)
}

pub async fn check_job_status(job: job::Model, force_notification: bool) {
    let job_id = job.job_id.unwrap_or(0);
    debug!(
        "check_job_status: starting for job_id={}, force={}",
        job_id, force_notification
    );
    let ws = get_websocket_client();
    if ws.is_connection_closed() || !ws.is_server_ready() {
        info!(
            "Skipping status check for job {} while WebSocket is disconnected",
            job_id
        );
        return;
    }

    let details = get_job_details(&job);

    debug!(
        "check_job_status: calling bundle status for job_id={}",
        job_id
    );
    let status_start = std::time::Instant::now();
    let bundle_hash_clone = job.bundle_hash.clone();
    let details_clone = details.clone();
    let status_json = tokio::task::spawn_blocking(move || {
        BundleManager::singleton().run_bundle_json("status", &bundle_hash_clone, &details_clone, "")
    })
    .await
    .unwrap_or_else(|e| {
        error!("check_job_status: spawn_blocking error: {}", e);
        serde_json::Value::Null
    });
    debug!(
        "check_job_status: bundle status call completed in {:?} for job_id={}",
        status_start.elapsed(),
        job_id
    );

    if let Some(statuses) = status_json["status"].as_array() {
        for stat in statuses {
            let info = stat["info"].as_str().unwrap_or("");
            let json_status = &stat["status"];
            let what = stat["what"].as_str().unwrap_or("");

            if json_status.is_null() {
                trace!("check_job_status: jsonStatus was null");
                continue;
            }

            let status = capped_status_from_json(json_status);
            let mut v_status = db::get_job_status_by_job_id_and_what(job.id, what)
                .await
                .unwrap_or_else(|e| {
                    error!(
                        "check_job_status: failed to read status for job_id={}, what={}: {}",
                        job_id, what, e
                    );
                    Vec::new()
                });

            if v_status.len() > 1 {
                let ids: Vec<i64> = v_status.iter().map(|s| s.id).collect();
                if let Err(e) = db::delete_status_by_id_list(ids).await {
                    error!(
                        "check_job_status: failed to delete duplicate statuses for job_id={}: {}",
                        job_id, e
                    );
                }
                v_status = vec![];
            }

            if force_notification
                || v_status.is_empty()
                || status != state_to_u32(v_status[0].state)
            {
                debug!(
                    "check_job_status: updating status for job_id={}, what={}, status={}",
                    job_id, what, status
                );
                let mut state_item = if v_status.is_empty() {
                    jobstatus::Model {
                        id: 0,
                        job_id: job.id,
                        what: what.to_string(),
                        state: status_to_i32(status),
                    }
                } else {
                    v_status[0].clone()
                };

                state_item.what = what.to_string();
                state_item.state = status_to_i32(status);
                debug!("check_job_status: saving status to DB");
                if let Err(e) = db::save_status(state_item).await {
                    error!("Failed to save status for job {}: {}", job_id, e);
                }

                queue_job_update(job_id, what, status, info);
                debug!("check_job_status: update message queued on ws");
            }
        }
    }

    let v_status = db::get_job_status_by_job_id(job.id)
        .await
        .unwrap_or_else(|e| {
            error!(
                "check_job_status: failed to read status for job_id={}: {}",
                job_id, e
            );
            Vec::new()
        });
    let job_error = v_status
        .iter()
        .filter(|state| {
            state_to_u32(state.state) >= ERROR && state_to_u32(state.state) != COMPLETED
        })
        .map(|state| state_to_u32(state.state))
        .next_back()
        .unwrap_or(0);

    let job_complete = v_status
        .iter()
        .all(|state| is_terminal_status(state_to_u32(state.state)));

    let completion_status = v_status
        .iter()
        .map(|state| state_to_u32(state.state))
        .rfind(|status| is_terminal_status(*status))
        .unwrap_or(COMPLETED);

    if job_error != 0 || (status_json["complete"].as_bool().unwrap_or(false) && job_complete) {
        debug!("check_job_status: job complete, saving to DB");
        let mut job_to_save = job.clone();
        job_to_save.running = false;
        if let Err(e) = db::save_job(job_to_save).await {
            error!("Failed to save job {} as complete: {}", job_id, e);
        }

        debug!("check_job_status: archiving job");
        if let Err(e) = archive_job(&job).await {
            warn!("Archive failed for job {}: {}", job.job_id.unwrap_or(0), e);
        }

        queue_job_update(
            job_id,
            JOB_COMPLETION_SOURCE,
            if job_error != 0 {
                job_error
            } else {
                completion_status
            },
            "Job has completed",
        );
        trace!("check_job_status: job completion message queued on ws");
    }
}

pub async fn check_all_jobs_status() {
    let ws = get_websocket_client();
    if ws.is_connection_closed() || !ws.is_server_ready() {
        debug!("Skipping job status check while WebSocket is disconnected");
        return;
    }

    trace!("Checking status of running jobs...");
    let get_running_start = std::time::Instant::now();
    let jobs = match db::get_running_jobs().await {
        Ok(j) => j,
        Err(e) => {
            warn!("Failed to get running jobs: {}", e);
            return;
        }
    };
    debug!(
        "There are {} running jobs (get_running_jobs took {:?}).",
        jobs.len(),
        get_running_start.elapsed()
    );

    let mut handles = vec![];
    for job in jobs {
        let job_id = job.job_id.unwrap_or(0);
        debug!(
            "check_all_jobs_status: spawning status check for job_id={}",
            job_id
        );
        handles.push(tokio::spawn(check_job_status(job, false)));
    }

    let wait_start = std::time::Instant::now();
    debug!(
        "check_all_jobs_status: waiting for {} status checks to complete",
        handles.len()
    );
    let total = handles.len();
    for (idx, handle) in handles.into_iter().enumerate() {
        if let Err(e) = handle.await {
            warn!(
                "check_all_jobs_status: status check {}/{} panicked: {}",
                idx + 1,
                total,
                e
            );
        }
        debug!(
            "check_all_jobs_status: status check {}/{} completed after {:?}",
            idx + 1,
            total,
            wait_start.elapsed()
        );
    }
    debug!(
        "check_all_jobs_status: all status checks completed in {:?}",
        wait_start.elapsed()
    );
}

pub async fn archive_job(job: &job::Model) -> Result<(), String> {
    let working_dir = job.working_directory.clone();
    let job_id = job.job_id.unwrap_or(0);

    debug!("Archiving job {}", job_id);

    let result = tokio::task::spawn_blocking(move || {
        let dir = Path::new(&working_dir);
        let archive_path = dir.join(ARCHIVE_FILE_NAME);
        archive_dir(dir, &archive_path)
    })
    .await;

    match result {
        Ok(Ok(())) => {
            debug!("Archiving job {} completed successfully", job_id);
            Ok(())
        }
        Ok(Err(e)) => {
            error!("Failed to archive job {}: {}", job_id, e);
            Err(e)
        }
        Err(e) => {
            let msg = format!("Failed to spawn archive task for job {job_id}: {e}");
            error!("{}", msg);
            Err(msg)
        }
    }
}

pub(crate) fn archive_dir(dir: &Path, archive_path: &Path) -> Result<(), String> {
    archive_dir_with_limit(dir, archive_path, MAX_ARCHIVE_SIZE_BYTES)
}

fn archive_dir_with_limit(dir: &Path, archive_path: &Path, max_bytes: u64) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Err("Refusing to archive an empty directory path".to_string());
    }

    if !dir.is_dir() {
        return Err(format!(
            "Refusing to archive a non-directory path: {}",
            dir.display()
        ));
    }

    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(archive_path)
        .map_err(|e| format!("Failed to create archive file: {e}"))?;

    let result = (|| {
        let limiter = ArchiveSizeLimiter {
            inner: file,
            written: 0,
            max: max_bytes,
        };
        let encoder = GzEncoder::new(limiter, Compression::default());
        let mut builder = Builder::new(encoder);
        builder.follow_symlinks(false);

        for entry in WalkDir::new(dir)
            .into_iter()
            .filter_entry(|e| e.path() != archive_path)
            .skip(1)
        {
            let entry = entry.map_err(|e| format!("Failed to read directory entry: {e}"))?;
            let path = entry.path();
            let rel = path.strip_prefix(dir).unwrap_or(path);
            let file_type = entry.file_type();
            if file_type.is_dir() {
                builder
                    .append_dir(rel, path)
                    .map_err(|e| format!("Failed to append dir {}: {}", path.display(), e))?;
            } else {
                builder
                    .append_path_with_name(path, rel)
                    .map_err(|e| format!("Failed to append path {}: {}", path.display(), e))?;
            }
        }

        let encoder = builder
            .into_inner()
            .map_err(|e| format!("Failed to finish archive: {e}"))?;
        encoder
            .finish()
            .map_err(|e| format!("Failed to finish archive: {e}"))?;
        Ok(())
    })();

    if result.is_err() {
        if let Err(e) = std::fs::remove_file(archive_path) {
            warn!(
                "archive_dir_with_limit: Failed to remove partial archive {:?}: {}",
                archive_path, e
            );
        }
    }

    result
}

async fn reload_job_or_abort(job_model: &mut job::Model, job_id: i64, context: &str) -> bool {
    match db::get_job_by_id(job_model.id).await {
        Ok(Some(j)) => {
            *job_model = j;
            false
        }
        Ok(None) => {
            warn!("Cancel: job {} disappeared after {}", job_id, context);
            true
        }
        Err(e) => {
            warn!(
                "Cancel: DB error reloading job {} after {}: {}",
                job_id, context, e
            );
            true
        }
    }
}

async fn run_bundle_bool_for_job(
    context: &str,
    function_name: &str,
    bundle_hash: &str,
    details: &Value,
) -> bool {
    let function_name = function_name.to_string();
    let bundle_hash_clone = bundle_hash.to_string();
    let details_clone = details.clone();
    tokio::task::spawn_blocking(move || {
        BundleManager::singleton().run_bundle_bool(
            &function_name,
            &bundle_hash_clone,
            &details_clone,
            "",
        )
    })
    .await
    .unwrap_or_else(|e| {
        error!("{}: spawn_blocking error: {}", context, e);
        false
    })
}

async fn get_or_create_job_or_abort(job_id: i64, context: &str) -> Option<job::Model> {
    match db::get_or_create_by_job_id(job_id).await {
        Ok(j) => Some(j),
        Err(e) => {
            error!("DB Error in {}: {}", context, e);
            None
        }
    }
}

pub fn handle_job_cancel(mut msg: Message) {
    tokio::spawn(async move {
        let job_id = i64::from(msg.pop_uint());

        let Some(mut job_model) = get_or_create_job_or_abort(job_id, "handle_job_cancel").await
        else {
            return;
        };

        if job_model.id == 0 || !job_model.running || job_model.submitting {
            warn!(
                "Job does not exist ({}), or job is in an invalid state",
                job_id
            );

            if !job_model.submitting {
                queue_job_update(
                    job_id,
                    JOB_COMPLETION_SOURCE,
                    CANCELLED,
                    "Job has been cancelled",
                );
            }
            return;
        }

        // Check if already cancelled before doing status check
        let db_status = match db::get_job_status_by_job_id(job_model.id).await {
            Ok(s) => s,
            Err(e) => {
                warn!("Cancel: failed to read status for job {}: {}", job_id, e);
                vec![]
            }
        };
        if db_status.iter().any(|s| state_to_u32(s.state) == CANCELLED) {
            debug!(
                "Job {} already has CANCELLED status, skipping cancel",
                job_id
            );
            return;
        }

        // Force a status check
        debug!("Cancel: About to check status for job {}", job_id);
        check_job_status(job_model.clone(), false).await;
        if reload_job_or_abort(&mut job_model, job_id, "status check").await {
            return;
        }
        debug!(
            "Cancel: After status check, job.running = {}",
            job_model.running
        );

        if !job_model.running {
            warn!(
                "Job {} is not running so cannot be cancelled, nothing to do.",
                job_id
            );
            return;
        }

        let details = get_job_details(&job_model);

        let cancelled = run_bundle_bool_for_job(
            "handle_job_cancel",
            "cancel",
            &job_model.bundle_hash,
            &details,
        )
        .await;

        if !cancelled {
            warn!("Job {} could not be cancelled by the bundle.", job_id);
            return;
        }

        if reload_job_or_abort(&mut job_model, job_id, "cancel").await {
            return;
        }
        check_job_status(job_model.clone(), false).await;

        let db_status = match db::get_job_status_by_job_id(job_model.id).await {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    "Cancel: failed to read status after cancel for job {}: {}",
                    job_id, e
                );
                vec![]
            }
        };
        if db_status.iter().any(|s| state_to_u32(s.state) == CANCELLED) {
            return;
        }

        job_model.running = false;
        if let Err(e) = db::save_job(job_model.clone()).await {
            error!("Failed to save job {} after cancel: {}", job_id, e);
        }

        if let Err(e) = archive_job(&job_model).await {
            warn!("Archive failed for job {}: {}", job_id, e);
        }

        queue_job_update(
            job_id,
            JOB_COMPLETION_SOURCE,
            CANCELLED,
            "Job has been cancelled",
        );
    });
}

pub fn handle_job_delete(mut msg: Message) {
    tokio::spawn(async move {
        let job_id = i64::from(msg.pop_uint());

        let Some(mut job_model) = get_or_create_job_or_abort(job_id, "handle_job_delete").await
        else {
            return;
        };

        if job_model.id == 0 || job_model.running || job_model.submitting || job_model.deleted {
            warn!(
                "Job does not exist ({}), is currently running, or has already been deleted.",
                job_id
            );

            if job_model.id == 0 || job_model.deleted {
                queue_job_update(
                    job_id,
                    JOB_COMPLETION_SOURCE,
                    DELETED,
                    "Job has been deleted",
                );
            }
            return;
        }

        if job_model.deleting {
            return;
        }

        job_model.deleting = true;
        job_model = match save_job_or_abort(job_model, "for delete").await {
            Some(j) => j,
            None => return,
        };

        let details = get_job_details(&job_model);

        let deleted = run_bundle_bool_for_job(
            "handle_job_delete",
            "delete",
            &job_model.bundle_hash,
            &details,
        )
        .await;

        if !deleted {
            job_model.deleting = false;
            if let Err(e) = db::save_job(job_model).await {
                error!("Failed to save job {} after failed delete: {}", job_id, e);
            }
            warn!("Job {} could not be deleted by the bundle.", job_id);
            return;
        }

        job_model.deleting = false;
        job_model.deleted = true;
        if let Err(e) = db::save_job(job_model.clone()).await {
            error!("Failed to save job {} as deleted: {}", job_id, e);
        }

        queue_job_update(
            job_id,
            JOB_COMPLETION_SOURCE,
            DELETED,
            "Job has been deleted",
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::DB_RESPONSE;
    use crate::websocket::{
        reset_websocket_client_for_test, set_websocket_client, MockWebsocketClient,
    };
    use flate2::read::GzDecoder;
    use mockall::predicate::{always, eq};
    use serde_json::json;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tar::Archive;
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

    #[test]
    fn capped_status_from_json_caps_oversized_value() {
        let oversized = json!(u64::from(u32::MAX) + 1);
        assert_eq!(capped_status_from_json(&oversized), u32::MAX);
    }

    #[test]
    fn capped_status_from_json_returns_normal_value() {
        assert_eq!(capped_status_from_json(&json!(42)), 42);
        assert_eq!(capped_status_from_json(&json!(0)), 0);
    }

    #[test]
    fn capped_status_from_json_handles_null() {
        assert_eq!(capped_status_from_json(&Value::Null), 0);
    }

    #[test]
    #[serial_test::serial]
    fn status_to_i32_caps_overflow_to_i32_max() {
        assert_eq!(status_to_i32(0), 0);
        assert_eq!(status_to_i32(i32::MAX as u32), i32::MAX);
        assert_eq!(status_to_i32(i32::MAX as u32 + 1), i32::MAX);
        assert_eq!(status_to_i32(u32::MAX), i32::MAX);
    }

    #[test]
    fn state_to_u32_caps_negative_state_to_max() {
        assert_eq!(state_to_u32(-1), u32::MAX);
        assert_eq!(state_to_u32(0), 0);
        assert_eq!(state_to_u32(ERROR as i32), ERROR);
    }

    #[test]
    #[serial_test::serial]
    fn get_default_job_details_includes_cluster_from_config() {
        let saved = crate::config::TEST_CONFIG.lock().unwrap().clone();
        *crate::config::TEST_CONFIG.lock().unwrap() = Some(json!({
            "cluster": "ozstar",
            "pythonLibrary": "/usr/lib/libpython3.so",
            "websocketEndpoint": "ws://127.0.0.1:0/ws/",
        }));

        let details = get_default_job_details();
        assert_eq!(details["cluster"], "ozstar");

        *crate::config::TEST_CONFIG.lock().unwrap() = saved;
    }

    #[test]
    #[serial_test::serial]
    fn get_job_details_includes_cluster_job_id_and_scheduler_id() {
        let saved = crate::config::TEST_CONFIG.lock().unwrap().clone();
        *crate::config::TEST_CONFIG.lock().unwrap() = Some(json!({
            "cluster": "ozstar",
            "pythonLibrary": "/usr/lib/libpython3.so",
            "websocketEndpoint": "ws://127.0.0.1:0/ws/",
        }));

        let details = get_job_details(&make_job_model());
        assert_eq!(details["cluster"], "ozstar");
        assert_eq!(details["job_id"], 1234);
        assert_eq!(details["scheduler_id"], 4321);

        *crate::config::TEST_CONFIG.lock().unwrap() = saved;
    }

    #[test]
    #[serial_test::serial]
    fn get_job_details_serializes_none_ids_as_null() {
        let saved = crate::config::TEST_CONFIG.lock().unwrap().clone();
        *crate::config::TEST_CONFIG.lock().unwrap() = Some(json!({
            "cluster": "ozstar",
            "pythonLibrary": "/usr/lib/libpython3.so",
            "websocketEndpoint": "ws://127.0.0.1:0/ws/",
        }));

        let mut job_model = make_job_model();
        job_model.job_id = None;
        job_model.scheduler_id = None;

        let details = get_job_details(&job_model);
        assert!(details["job_id"].is_null());
        assert!(details["scheduler_id"].is_null());

        *crate::config::TEST_CONFIG.lock().unwrap() = saved;
    }

    fn make_job_model() -> job::Model {
        job::Model {
            id: 7,
            job_id: Some(1234),
            scheduler_id: Some(4321),
            submitting: false,
            submitting_count: 0,
            bundle_hash: "old-hash".to_string(),
            working_directory: "/old".to_string(),
            running: true,
            deleting: false,
            deleted: false,
        }
    }

    #[test]
    fn cap_scheduler_id_caps_overflow_to_i64_max() {
        assert_eq!(cap_scheduler_id(u64::MAX), i64::MAX);
        assert_eq!(cap_scheduler_id(i64::MAX as u64), i64::MAX);
        assert_eq!(cap_scheduler_id(0), 0);
        assert_eq!(cap_scheduler_id(42), 42);
    }

    #[test]
    fn saturating_increment_submit_count_saturates_at_i32_max() {
        assert_eq!(saturating_increment_submit_count(0), 1);
        assert_eq!(saturating_increment_submit_count(i32::MAX), i32::MAX);
        assert_eq!(saturating_increment_submit_count(i32::MAX - 1), i32::MAX);
    }

    #[test]
    #[serial_test::serial]
    fn reload_job_or_abort_reloads_job_when_found() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_send_db_request().times(1).returning(|_| {
            let mut resp = Message::new(DB_RESPONSE, Priority::Highest, "database");
            resp.push_uint(1);
            resp.push_ulong(99);
            resp.push_ulong(1234);
            resp.push_ulong(4321);
            resp.push_bool(false);
            resp.push_uint(0);
            resp.push_string("bundle-hash");
            resp.push_string("/tmp/workdir");
            resp.push_bool(false);
            resp.push_bool(false);
            resp.push_bool(false);
            Box::pin(async move { Ok(resp) })
        });
        set_websocket_client(Arc::new(mock));

        let mut job_model = make_job_model();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let aborted = rt.block_on(async { reload_job_or_abort(&mut job_model, 7, "cancel").await });

        assert!(!aborted);
        assert_eq!(job_model.id, 99);
        assert_eq!(job_model.job_id, Some(1234));
        assert_eq!(job_model.scheduler_id, Some(4321));
        assert_eq!(job_model.bundle_hash, "bundle-hash");
        assert_eq!(job_model.working_directory, "/tmp/workdir");
        assert!(!job_model.running);
    }

    #[test]
    #[serial_test::serial]
    fn reload_job_or_abort_aborts_when_job_disappeared() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_send_db_request().times(1).returning(|_| {
            let mut resp = Message::new(DB_RESPONSE, Priority::Highest, "database");
            resp.push_uint(0);
            Box::pin(async move { Ok(resp) })
        });
        set_websocket_client(Arc::new(mock));

        let mut job_model = make_job_model();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let aborted = rt.block_on(async { reload_job_or_abort(&mut job_model, 7, "cancel").await });

        assert!(aborted);
        assert_eq!(job_model.id, 7);
        assert_eq!(job_model.job_id, Some(1234));
        assert!(job_model.running);
    }

    #[test]
    #[serial_test::serial]
    fn reload_job_or_abort_aborts_on_db_error() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_send_db_request().times(1).returning(|_| {
            Box::pin(async move {
                Err(Box::new(std::io::Error::other("db connection failed"))
                    as Box<dyn std::error::Error + Send + Sync>)
            })
        });
        set_websocket_client(Arc::new(mock));

        let mut job_model = make_job_model();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let aborted = rt.block_on(async { reload_job_or_abort(&mut job_model, 7, "cancel").await });

        assert!(aborted);
        assert_eq!(job_model.id, 7);
        assert_eq!(job_model.job_id, Some(1234));
        assert!(job_model.running);
    }

    #[test]
    #[serial_test::serial]
    fn save_job_or_abort_returns_saved_job_on_success() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_send_db_request().times(1).returning(|_| {
            let mut resp = Message::new(DB_RESPONSE, Priority::Highest, "database");
            resp.push_ulong(99);
            Box::pin(async move { Ok(resp) })
        });
        set_websocket_client(Arc::new(mock));

        let rt = tokio::runtime::Runtime::new().unwrap();
        let saved = rt.block_on(async { save_job_or_abort(make_job_model(), "test").await });

        let saved = saved.expect("save_job_or_abort should return Some on success");
        assert_eq!(saved.id, 99);
        assert_eq!(saved.job_id, Some(1234));
        assert_eq!(saved.scheduler_id, Some(4321));
        assert_eq!(saved.bundle_hash, "old-hash");
        assert_eq!(saved.working_directory, "/old");
    }

    #[test]
    #[serial_test::serial]
    fn save_job_or_abort_returns_none_on_db_error() {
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
        let saved = rt.block_on(async { save_job_or_abort(make_job_model(), "test").await });

        assert!(saved.is_none());
    }

    #[test]
    #[serial_test::serial]
    fn get_or_create_job_or_abort_returns_job_on_success() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_send_db_request().times(1).returning(|_| {
            let mut resp = Message::new(DB_RESPONSE, Priority::Highest, "database");
            resp.push_uint(1);
            resp.push_ulong(11);
            resp.push_ulong(22);
            resp.push_ulong(33);
            resp.push_bool(true);
            resp.push_uint(4);
            resp.push_string("bundle-hash");
            resp.push_string("/tmp/workdir");
            resp.push_bool(true);
            resp.push_bool(false);
            resp.push_bool(false);
            Box::pin(async move { Ok(resp) })
        });
        set_websocket_client(Arc::new(mock));

        let rt = tokio::runtime::Runtime::new().unwrap();
        let job = rt.block_on(async { get_or_create_job_or_abort(22, "test").await });

        let job = job.expect("get_or_create_job_or_abort should return Some on success");
        assert_eq!(job.id, 11);
        assert_eq!(job.job_id, Some(22));
        assert_eq!(job.scheduler_id, Some(33));
        assert_eq!(job.bundle_hash, "bundle-hash");
        assert_eq!(job.working_directory, "/tmp/workdir");
    }

    #[test]
    #[serial_test::serial]
    fn get_or_create_job_or_abort_returns_none_on_db_error() {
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
        let job = rt.block_on(async { get_or_create_job_or_abort(22, "test").await });

        assert!(job.is_none());
    }

    #[test]
    fn run_bundle_bool_for_job_returns_true_on_success() {
        crate::tests::init_python_global();
        let fixture = crate::tests::fixtures::bundle_fixture::BundleFixture::new();
        let bundle_hash = "test_run_bundle_bool_for_job";
        fixture.write_job_cancel(bundle_hash, "True");
        BundleManager::initialize(fixture.get_bundle_path().to_string_lossy().to_string());

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(run_bundle_bool_for_job(
            "test_context",
            "cancel",
            bundle_hash,
            &json!({}),
        ));
        assert!(result);
    }

    #[test]
    fn run_bundle_bool_for_job_returns_false_on_spawn_blocking_failure() {
        BundleManager::reset_singleton_for_test();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(run_bundle_bool_for_job(
            "test_context",
            "cancel",
            "uninitialized_hash",
            &json!({}),
        ));
        assert!(!result);
    }

    #[test]
    fn archive_job_creates_archive_in_working_dir_on_success() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        std::fs::write(temp_dir.path().join("test.txt"), "content").unwrap();

        let job_model = job::Model {
            id: 1,
            job_id: Some(1234),
            scheduler_id: Some(4321),
            submitting: false,
            submitting_count: 0,
            bundle_hash: "hash".to_string(),
            working_directory: temp_dir.path().to_string_lossy().to_string(),
            running: false,
            deleted: false,
            deleting: false,
        };

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(archive_job(&job_model));

        assert!(result.is_ok());
        assert!(temp_dir.path().join(ARCHIVE_FILE_NAME).exists());
    }

    #[test]
    fn archive_job_returns_err_when_working_dir_missing() {
        let missing_dir = "/not/a/real/path/that/exists/archive_job_test";

        let job_model = job::Model {
            id: 1,
            job_id: Some(1234),
            scheduler_id: Some(4321),
            submitting: false,
            submitting_count: 0,
            bundle_hash: "hash".to_string(),
            working_directory: missing_dir.to_string(),
            running: false,
            deleted: false,
            deleting: false,
        };

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(archive_job(&job_model));

        assert!(result.is_err());
    }

    fn archive_entry_names(archive_path: &Path) -> Vec<String> {
        let file = std::fs::File::open(archive_path).unwrap();
        let decoder = GzDecoder::new(file);
        let mut archive = Archive::new(decoder);
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn archive_dir_produces_valid_tar_gz_with_files_and_subdirs() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(src.join("subdir")).unwrap();
        std::fs::write(src.join("root.txt"), b"root").unwrap();
        std::fs::write(src.join("subdir").join("nested.txt"), b"nested").unwrap();

        let archive_path = temp_dir.path().join("out.tar.gz");
        archive_dir(&src, &archive_path).unwrap();

        let names = archive_entry_names(&archive_path);
        assert!(names.iter().any(|n| n == "root.txt"));
        assert!(names.iter().any(|n| n == "subdir"));
        assert!(names.iter().any(|n| n == "subdir/nested.txt"));
    }

    #[test]
    fn archive_dir_excludes_pre_existing_archive_file() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("keep.txt"), b"keep").unwrap();
        std::fs::write(src.join(ARCHIVE_FILE_NAME), b"stale archive").unwrap();

        let archive_path = src.join(ARCHIVE_FILE_NAME);
        archive_dir(&src, &archive_path).unwrap();

        let names = archive_entry_names(&archive_path);
        assert!(names.iter().any(|n| n == "keep.txt"));
        assert!(!names.iter().any(|n| n == ARCHIVE_FILE_NAME));
    }

    #[test]
    fn archive_dir_includes_nested_file_named_like_archive() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(src.join("subdir")).unwrap();
        std::fs::write(src.join("keep.txt"), b"keep").unwrap();
        std::fs::write(src.join("subdir").join(ARCHIVE_FILE_NAME), b"nested").unwrap();

        let archive_path = src.join(ARCHIVE_FILE_NAME);
        archive_dir(&src, &archive_path).unwrap();

        let names = archive_entry_names(&archive_path);
        assert!(names.iter().any(|n| n == "keep.txt"));
        assert!(names.iter().any(|n| n == "subdir/archive.tar.gz"));
        assert!(!names.iter().any(|n| n == ARCHIVE_FILE_NAME));
    }

    #[test]
    fn archive_dir_returns_error_for_empty_source_dir() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let archive_path = temp_dir.path().join(ARCHIVE_FILE_NAME);

        let result = archive_dir(Path::new(""), &archive_path);

        assert!(result.is_err());
        assert!(!archive_path.exists());
    }

    #[test]
    fn archive_dir_returns_error_for_missing_source_dir() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let missing = temp_dir.path().join("does-not-exist");
        let archive_path = missing.join(ARCHIVE_FILE_NAME);

        assert!(archive_dir(&missing, &archive_path).is_err());
    }

    #[test]
    fn archive_dir_returns_error_for_non_directory_source() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src = temp_dir.path().join("regular-file");
        std::fs::write(&src, b"not a directory").unwrap();
        let archive_path = temp_dir.path().join(ARCHIVE_FILE_NAME);

        let result = archive_dir(&src, &archive_path);

        assert!(result.is_err());
        assert!(!archive_path.exists());
    }

    #[test]
    fn archive_dir_returns_err_when_archive_exceeds_size_limit() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();

        let mut big = Vec::with_capacity(256 * 1024);
        let mut x: u32 = 0x1234_5678;
        while big.len() < big.capacity() {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            big.push((x >> 24) as u8);
        }
        std::fs::write(src.join("big.bin"), &big).unwrap();

        let archive_path = temp_dir.path().join("out.tar.gz");
        let result = archive_dir_with_limit(&src, &archive_path, 1024);

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("size limit"));
        assert!(!archive_path.exists());
    }

    #[test]
    fn archive_dir_propagates_gzip_finalization_error() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("data.txt"), b"payload").unwrap();

        let probe_path = temp_dir.path().join("probe.tar.gz");
        archive_dir_with_limit(&src, &probe_path, u64::MAX).unwrap();
        let full_size = std::fs::metadata(&probe_path).unwrap().len();
        std::fs::remove_file(&probe_path).unwrap();

        let archive_path = temp_dir.path().join("out.tar.gz");
        let result = archive_dir_with_limit(&src, &archive_path, full_size - 8);

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("size limit"));
        assert!(!archive_path.exists());
    }

    #[test]
    fn archive_dir_succeeds_when_below_size_limit() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("small.txt"), b"small").unwrap();

        let archive_path = temp_dir.path().join("out.tar.gz");
        let result = archive_dir_with_limit(&src, &archive_path, 1024 * 1024);

        assert!(result.is_ok());
        assert!(archive_path.exists());
    }

    #[test]
    fn archive_dir_refuses_to_follow_symlink_at_archive_path() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("keep.txt"), b"keep").unwrap();

        let victim = temp_dir.path().join("victim.txt");
        std::fs::write(&victim, b"do not overwrite").unwrap();

        let archive_path = src.join(ARCHIVE_FILE_NAME);
        std::os::unix::fs::symlink(&victim, &archive_path).unwrap();

        let result = archive_dir(&src, &archive_path);

        assert!(result.is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"do not overwrite");
        assert!(std::fs::symlink_metadata(&archive_path)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn queue_job_update_queues_update_job_wire_format() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_queue_message()
            .with(always(), always(), eq(Priority::Medium))
            .times(1)
            .returning(|source, data, priority| {
                assert_eq!(source, "42");
                assert_eq!(priority, Priority::Medium);
                let mut msg = Message::from_data(data);
                assert_eq!(msg.id, UPDATE_JOB);
                assert_eq!(msg.source, "42");
                assert_eq!(msg.pop_uint(), 42);
                assert_eq!(msg.pop_string(), SYSTEM_SOURCE);
                assert_eq!(msg.pop_uint(), ERROR);
                assert_eq!(msg.pop_string(), "Job has failed");
            });
        set_websocket_client(Arc::new(mock));

        queue_job_update(42, SYSTEM_SOURCE, ERROR, "Job has failed");
    }

    #[test]
    fn queue_job_update_caps_job_id_above_u32_max() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_queue_message()
            .with(always(), always(), eq(Priority::Medium))
            .times(1)
            .returning(|source, data, priority| {
                assert_eq!(source, "4294967298");
                assert_eq!(priority, Priority::Medium);
                let mut msg = Message::from_data(data);
                assert_eq!(msg.id, UPDATE_JOB);
                assert_eq!(msg.pop_uint(), u32::MAX);
                assert_eq!(msg.pop_string(), SYSTEM_SOURCE);
                assert_eq!(msg.pop_uint(), ERROR);
                assert_eq!(msg.pop_string(), "Job has failed");
            });
        set_websocket_client(Arc::new(mock));

        let logs = capture_logs(|| {
            queue_job_update(4_294_967_298, SYSTEM_SOURCE, ERROR, "Job has failed");
        });
        assert!(
            logs.contains("truncated to u32::MAX"),
            "expected truncation warning, got: {logs}"
        );
    }

    #[test]
    fn queue_job_update_does_not_warn_for_in_range_job_id() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_queue_message()
            .with(always(), always(), eq(Priority::Medium))
            .times(1)
            .returning(|_source, _data, _priority| {});
        set_websocket_client(Arc::new(mock));

        let logs = capture_logs(|| {
            queue_job_update(42, SYSTEM_SOURCE, ERROR, "Job has failed");
        });
        assert!(
            !logs.contains("truncated to u32::MAX"),
            "expected no truncation warning, got: {logs}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn check_job_status_returns_early_when_websocket_disconnected() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_is_connection_closed().return_const(true);
        mock.expect_is_server_ready().return_const(false);
        mock.expect_send_db_request().times(0);
        mock.expect_queue_message().times(0);
        set_websocket_client(Arc::new(mock));

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(check_job_status(make_job_model(), true));
    }

    #[test]
    #[serial_test::serial]
    fn check_all_jobs_status_returns_early_when_websocket_disconnected() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_is_connection_closed().return_const(true);
        mock.expect_is_server_ready().return_const(false);
        mock.expect_send_db_request().times(0);
        mock.expect_queue_message().times(0);
        set_websocket_client(Arc::new(mock));

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(check_all_jobs_status());
    }

    #[test]
    #[serial_test::serial]
    fn check_all_jobs_status_returns_early_when_get_running_jobs_fails() {
        reset_websocket_client_for_test();
        let mut mock = MockWebsocketClient::new();
        mock.expect_is_connection_closed().return_const(false);
        mock.expect_is_server_ready().return_const(true);
        mock.expect_send_db_request().times(1).returning(|_| {
            Box::pin(async move {
                Err(Box::new(std::io::Error::other("db connection failed"))
                    as Box<dyn std::error::Error + Send + Sync>)
            })
        });
        mock.expect_queue_message().times(0);
        set_websocket_client(Arc::new(mock));

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(check_all_jobs_status());
    }

    #[test]
    #[serial_test::serial]
    fn handle_job_submit_returns_early_when_websocket_disconnected() {
        reset_websocket_client_for_test();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut mock = MockWebsocketClient::new();
        mock.expect_is_connection_closed().return_const(false);
        mock.expect_is_server_ready().returning(move || {
            let _ = tx.send(());
            false
        });
        mock.expect_send_db_request().times(0);
        mock.expect_queue_message().times(0);
        set_websocket_client(Arc::new(mock));

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut msg_raw = Message::new(
                crate::messaging::SUBMIT_JOB,
                Priority::Medium,
                SYSTEM_SOURCE,
            );
            msg_raw.push_uint(1234);
            msg_raw.push_string("bundle-hash");
            msg_raw.push_string("params");
            let msg = Message::from_data(msg_raw.get_data().clone());
            handle_job_submit(msg);

            tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("spawned submit task should check server readiness");
        });
    }
}
