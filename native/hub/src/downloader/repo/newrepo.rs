use std::{
    collections::HashMap,
    error::Error,
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use derive_more::Debug;
use futures::StreamExt as _;
use tempfile::TempDir;
use tokio::{
    fs,
    io::{AsyncSeekExt, AsyncWriteExt, DuplexStream},
    sync::{Mutex, mpsc::UnboundedSender},
    time as tokio_time,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, instrument, warn};
use yarc::{
    app_list::{AppList, AppRelease},
    container::YarcReader,
    manifest::ReleaseManifest,
};

use super::{RepoAppList, RepoCapabilities, RepoDownloadResult};
use crate::{
    downloader::{AppDownloadProgress, TransferSpeedTracker, TransferStats, http_cache},
    models::{CloudApp, DownloadMode},
};
const YAAS_KEY_HEADER: &str = "x-yaas-key";
const STREAM_PROGRESS_INTERVAL_MILLIS: u128 = 500;
const SPEED_SAMPLE_WINDOW: Duration = Duration::from_secs(4);
const SLOW_NETWORK_WARNING_THRESHOLD: Duration = Duration::from_secs(8);
const LOCAL_DOWNLOAD_METADATA_PATHS: [&str; 2] = ["metadata.json", "release.json"];
const STAGED_DOWNLOAD_WORKERS: usize = 4;
const STAGED_MIN_PART_SIZE: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub(in crate::downloader) struct TransferTuning {
    pub(in crate::downloader) max_retries: usize,
    pub(in crate::downloader) max_total_retries: usize,
    pub(in crate::downloader) initial_retry_backoff: Duration,
    pub(in crate::downloader) max_retry_backoff: Duration,
    pub(in crate::downloader) stall_timeout: Duration,
    pub(in crate::downloader) retry_reset_bytes: u64,
    pub(in crate::downloader) min_part_size: u64,
}

impl Default for TransferTuning {
    fn default() -> Self {
        Self {
            max_retries: 5,
            max_total_retries: 32,
            initial_retry_backoff: Duration::from_millis(500),
            max_retry_backoff: Duration::from_secs(8),
            stall_timeout: Duration::from_secs(30),
            retry_reset_bytes: 256 * 1024,
            min_part_size: STAGED_MIN_PART_SIZE,
        }
    }
}

#[derive(Debug, Default)]
struct NewRepoRuntime {
    yarc_key: Option<[u8; 32]>,
    releases_by_full_name: HashMap<String, AppRelease>,
}

#[derive(Debug, Clone)]
pub(in crate::downloader) struct NewRepo {
    base_url: String,
    runtime: Arc<Mutex<NewRepoRuntime>>,
    tuning: TransferTuning,
}

impl NewRepo {
    pub(super) fn new(base_url: String) -> Self {
        Self {
            base_url,
            runtime: Arc::new(Mutex::new(NewRepoRuntime::default())),
            tuning: TransferTuning::default(),
        }
    }

    #[cfg(test)]
    fn with_tuning(mut self, tuning: TransferTuning) -> Self {
        self.tuning = tuning;
        self
    }

    fn list_url(&self) -> String {
        format!("{}/list", self.base_url)
    }

    fn manifest_url(&self, manifest_hash: &str) -> String {
        format!("{}/manifest/{manifest_hash}", self.base_url)
    }

    fn blob_url(&self, blob_hash: &str) -> String {
        format!("{}/blob/{blob_hash}", self.base_url)
    }

    async fn update_index(&self, releases: &[AppRelease], yarc_key: [u8; 32]) {
        let mut runtime = self.runtime.lock().await;
        runtime.yarc_key = Some(yarc_key);
        runtime.releases_by_full_name = releases
            .iter()
            .map(|release| (release.release_name.clone(), release.clone()))
            .collect();
    }

    async fn current_key(&self) -> Option<[u8; 32]> {
        self.runtime.lock().await.yarc_key
    }

    async fn release_for_download(&self, app_full_name: &str) -> Option<(AppRelease, [u8; 32])> {
        let runtime = self.runtime.lock().await;
        Some((runtime.releases_by_full_name.get(app_full_name)?.clone(), runtime.yarc_key?))
    }
}

impl NewRepo {
    fn id(&self) -> &'static str {
        "new-repo"
    }

    pub(super) fn capabilities() -> RepoCapabilities {
        RepoCapabilities {
            supports_remote_selection: false,
            supports_bandwidth_limit: false,
            supports_download_mode_selection: true,
            supports_donation_upload: false,
        }
    }

    pub(super) async fn list_remotes(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    #[instrument(
        level = "debug",
        name = "repo.load_app_list",
        skip(self, http_client, cancellation_token),
        fields(layout = %self.id())
    )]
    pub(super) async fn load_app_list(
        &self,
        cache_dir: &Path,
        http_client: &reqwest::Client,
        cancellation_token: CancellationToken,
    ) -> Result<RepoAppList> {
        ensure_not_cancelled(&cancellation_token)?;
        debug!(url = %self.list_url(), "Fetching app list decryption key");
        let yarc_key =
            match fetch_yarc_key(http_client, &self.list_url(), self.tuning, &cancellation_token)
                .await
            {
                Ok(key) => key,
                Err(error) => {
                    if let Some(existing) = self.current_key().await {
                        warn!(
                            error = error.as_ref() as &dyn Error,
                            "Failed to refresh decryption key, reusing cached key"
                        );
                        existing
                    } else {
                        return Err(error);
                    }
                }
            };

        let list_path = cache_remote_file(
            http_client,
            &self.list_url(),
            cache_dir,
            "newrepo/list.yarc",
            &cancellation_token,
        )
        .await
        .context("Failed to cache app list")?;
        ensure_not_cancelled(&cancellation_token)?;
        debug!(path = %list_path.display(), "Reading cached app list");

        let list_bytes = fs::read(&list_path)
            .await
            .with_context(|| format!("Failed to read {}", list_path.display()))?;
        let (app_list, _) = AppList::from_yarc(list_bytes.as_slice(), yarc_key)
            .await
            .context("Failed to decode app list")?;

        let mut apps = Vec::with_capacity(app_list.releases.len());
        for release in &app_list.releases {
            match cloud_app_from_release(release) {
                Ok(app) => apps.push(app),
                Err(error) => {
                    warn!(
                        release_name = release.release_name,
                        error = error.as_ref() as &dyn Error,
                        "Skipping malformed release"
                    );
                }
            }
        }

        self.update_index(&app_list.releases, yarc_key).await;
        info!(app_count = apps.len(), "Loaded app list");
        Ok(RepoAppList { apps, donation_blacklist: Vec::new() })
    }

    #[instrument(
        level = "debug",
        name = "repo.download_app",
        skip(self, http_client, progress_tx, cancellation_token),
        fields(layout = %self.id(), app_full_name = app_full_name)
    )]
    pub(super) async fn download_app(
        &self,
        app_full_name: &str,
        destination_dir: &Path,
        http_client: &reqwest::Client,
        download_mode: DownloadMode,
        progress_tx: UnboundedSender<AppDownloadProgress>,
        cancellation_token: CancellationToken,
    ) -> Result<RepoDownloadResult> {
        ensure_not_cancelled(&cancellation_token)?;
        info!(
            app_full_name,
            destination = %destination_dir.display(),
            "Starting app download"
        );
        let (release, yarc_key) =
            self.release_for_download(app_full_name).await.ok_or_else(|| {
                anyhow!(
                    "No release metadata found for `{app_full_name}`. Refresh the cloud app list \
                     and try again."
                )
            })?;
        debug!(
            release_name = %release.release_name,
            manifest_hash = %release.manifest_hash,
            "Resolved release metadata"
        );
        send_status(&progress_tx, "Fetching manifest...");
        debug!(
            manifest_hash = %release.manifest_hash,
            "Fetching manifest"
        );
        let manifest_url = self.manifest_url(&release.manifest_hash);
        let manifest_bytes =
            fetch_bytes_with_retries(http_client, &manifest_url, self.tuning, &cancellation_token)
                .await
                .context("Failed to fetch manifest")?;
        let (manifest, _) = ReleaseManifest::from_yarc(manifest_bytes.as_slice(), yarc_key)
            .await
            .context("Failed to decode manifest")?;

        ensure!(
            manifest.release_key == release.release_name,
            "Manifest release key mismatch for `{}`: expected `{}`, got `{}`",
            app_full_name,
            release.release_name,
            manifest.release_key
        );
        debug!(
            blob_id = %manifest.yarc_id,
            entry_count = manifest.entries.len(),
            yarc_size = manifest.yarc_size,
            plaintext_size = manifest.plaintext_size,
            "Decoded manifest"
        );

        if destination_dir.exists() {
            send_status(&progress_tx, "Checking existing files...");
            debug!(
                path = %destination_dir.display(),
                "Checking existing download against manifest"
            );
            match manifest
                .verify_directory_ignoring_paths(destination_dir, &LOCAL_DOWNLOAD_METADATA_PATHS)
                .await
            {
                Ok(true) => {
                    info!(
                        path = %destination_dir.display(),
                        "Skipping download because local files already match the latest manifest"
                    );
                    return Ok(RepoDownloadResult { skipped: true });
                }
                Ok(false) => {
                    debug!(
                        path = %destination_dir.display(),
                        "Existing download does not match the latest manifest, continuing with download"
                    );
                }
                Err(error) => {
                    warn!(
                        path = %destination_dir.display(),
                        error = &error as &dyn Error,
                        "Failed to verify existing download, continuing with download"
                    );
                }
            }
        }

        let destination_parent = destination_dir
            .parent()
            .ok_or_else(|| anyhow!("Download destination must have a parent directory"))?;
        fs::create_dir_all(destination_parent)
            .await
            .with_context(|| format!("Failed to create {}", destination_parent.display()))?;

        let temp_dir = create_temp_dir(destination_parent, app_full_name)?;
        let temp_dir_path = temp_dir.path();
        debug!(path = %temp_dir_path.display(), "Created temporary extraction directory");
        let download_result = async {
            send_status(&progress_tx, "Starting package download...");
            let blob_url = self.blob_url(&manifest.yarc_id);
            let transfer =
                PackageTransfer { client: http_client, url: &blob_url, tuning: self.tuning };
            match download_mode {
                DownloadMode::Staged => {
                    let package_path = temp_dir_path.join("package.yarc");
                    debug!(
                        blob_id = %manifest.yarc_id,
                        total_bytes = manifest.yarc_size,
                        path = %package_path.display(),
                        "Starting staged package download"
                    );
                    send_status(&progress_tx, "Downloading package...");
                    download_package_staged(
                        transfer,
                        &package_path,
                        manifest.yarc_size,
                        progress_tx.clone(),
                        cancellation_token.clone(),
                    )
                    .await
                    .context("Failed to download package")?;

                    ensure_not_cancelled(&cancellation_token)?;
                    send_status(&progress_tx, "Extracting package...");
                    debug!(path = %package_path.display(), "Starting staged package extraction");
                    let package_file = fs::File::open(&package_path)
                        .await
                        .with_context(|| format!("Failed to open {}", package_path.display()))?;
                    YarcReader::new(yarc_key)
                        .extract_to_directory(package_file, &temp_dir_path)
                        .await
                        .context("Failed to extract YARC package")?;
                    fs::remove_file(&package_path)
                        .await
                        .with_context(|| format!("Failed to remove {}", package_path.display()))?;
                }
                DownloadMode::Streamed => {
                    download_package_streamed(
                        transfer,
                        temp_dir_path,
                        yarc_key,
                        manifest.yarc_size,
                        progress_tx.clone(),
                        cancellation_token.clone(),
                    )
                    .await
                    .context("Failed to download package")?;
                }
            }

            ensure_not_cancelled(&cancellation_token)?;
            debug!("Restoring extracted file metadata from manifest");
            manifest
                .apply_metadata_to_directory(&temp_dir_path)
                .await
                .context("Failed to restore extracted YARC metadata")?;
            send_status(&progress_tx, "Verifying files...");
            debug!("Verifying extracted directory against manifest");
            ensure!(
                manifest
                    .verify_directory(&temp_dir_path)
                    .await
                    .context("Failed to verify extracted YARC package")?,
                "Downloaded package contents did not match the manifest"
            );

            send_status(&progress_tx, "Finalizing download...");
            debug!(
                from = %temp_dir_path.display(),
                to = %destination_dir.display(),
                "Replacing destination directory with verified extraction"
            );
            replace_directory(temp_dir_path, destination_dir).await
        }
        .await;

        if temp_dir_path.exists() {
            debug!(path = %temp_dir_path.display(), "Cleaning up temporary directory");
            if let Err(error) = cleanup_temp_dir(temp_dir_path).await {
                warn!(
                    path = %temp_dir_path.display(),
                    error = error.as_ref() as &dyn Error,
                    "Failed to clean up temporary directory"
                );
            } else {
                debug!(path = %temp_dir_path.display(), "Finished temporary cleanup");
            }
        }

        match &download_result {
            Ok(()) => info!(app_full_name, "Completed download"),
            Err(error) if cancellation_token.is_cancelled() => {
                info!(app_full_name, error = error.as_ref() as &dyn Error, "Download cancelled");
            }
            Err(error) => {
                warn!(app_full_name, error = error.as_ref() as &dyn Error, "Download failed");
            }
        }

        download_result.map(|()| RepoDownloadResult { skipped: false })
    }

    pub(super) async fn upload_donation_archive(
        &self,
        _archive_path: &Path,
        _stats_tx: Option<UnboundedSender<TransferStats>>,
        _cancellation_token: CancellationToken,
    ) -> Result<()> {
        bail!("App donations are not supported for the new-repo repository layout")
    }
}

fn cloud_app_from_release(release: &AppRelease) -> Result<CloudApp> {
    let version_code = release
        .version_code
        .trim()
        .parse::<u32>()
        .with_context(|| format!("Invalid version code: {}", release.version_code))?;
    let size = parse_size_mb_to_bytes(&release.megabytes)?;
    let last_updated = format_last_updated(release.last_modified_time)?;
    Ok(CloudApp::new(
        release.app_name.clone(),
        release.release_name.clone(),
        release.package_name.clone(),
        version_code,
        last_updated,
        size,
    ))
}

fn parse_size_mb_to_bytes(size_mb_str: &str) -> Result<u64> {
    let size_mb =
        size_mb_str.parse::<f64>().with_context(|| format!("Invalid size (MB): {size_mb_str}"))?;
    Ok((size_mb * 1000.0 * 1000.0) as u64)
}

fn format_last_updated(last_modified_time: u64) -> Result<String> {
    let timestamp = time::OffsetDateTime::from_unix_timestamp(last_modified_time as i64)
        .with_context(|| format!("Invalid release timestamp: {last_modified_time}"))?;
    Ok(format!(
        "{:04}-{:02}-{:02} {:02}:{:02} UTC",
        timestamp.year(),
        u8::from(timestamp.month()),
        timestamp.day(),
        timestamp.hour(),
        timestamp.minute()
    ))
}

async fn fetch_yarc_key(
    client: &reqwest::Client,
    url: &str,
    tuning: TransferTuning,
    cancellation_token: &CancellationToken,
) -> Result<[u8; 32]> {
    ensure_not_cancelled(cancellation_token)?;
    // Reserve time for the catalog GET and decode within the session's 30s deadline:
    // at most three 3s attempts and two backoffs of at most 2s each.
    let key_tuning = TransferTuning {
        stall_timeout: tuning.stall_timeout.min(Duration::from_secs(3)),
        max_retries: tuning.max_retries.min(2),
        max_retry_backoff: tuning.max_retry_backoff.min(Duration::from_secs(1)),
        ..tuning
    };
    let mut consecutive_failures = 0_usize;

    let response = loop {
        let attempt = async {
            let resp = send_with_timeout(
                client.head(url),
                url,
                key_tuning.stall_timeout,
                cancellation_token,
            )
            .await?;
            let status = resp.status();
            if is_retryable_status(status) {
                let retry_after = parse_retry_after(resp.headers());
                return Err(TransferAttemptError::Retryable {
                    error: anyhow!("HEAD request to {url} returned HTTP {status}"),
                    retry_after,
                });
            }
            resp.error_for_status()
                .with_context(|| format!("Failed to fetch YARC key from {url}"))
                .map_err(TransferAttemptError::Fatal)
        }
        .await;

        match attempt {
            Ok(resp) => break resp,
            Err(TransferAttemptError::Cancelled) => bail!("Operation cancelled"),
            Err(TransferAttemptError::Fatal(error)) => return Err(error),
            Err(TransferAttemptError::Retryable { error, retry_after }) => {
                consecutive_failures += 1;
                if consecutive_failures > key_tuning.max_retries {
                    return Err(error).with_context(|| {
                        format!(
                            "Failed to fetch YARC key from {url} after {} retries",
                            consecutive_failures.saturating_sub(1)
                        )
                    });
                }
                let delay = retry_delay(key_tuning, consecutive_failures, retry_after)
                    .with_context(|| error.to_string())?;
                warn!(
                    url,
                    attempt = consecutive_failures,
                    max_retries = key_tuning.max_retries,
                    delay_ms = delay.as_millis() as u64,
                    error = error.as_ref() as &dyn Error,
                    "Retrying YARC key request"
                );
                sleep_before_retry(delay, cancellation_token).await?;
            }
        }
    };

    let key_hex = response
        .headers()
        .get(YAAS_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| anyhow!("Worker response is missing `{YAAS_KEY_HEADER}` header"))?;
    parse_yarc_key_hex(key_hex)
}

fn parse_yarc_key_hex(value: &str) -> Result<[u8; 32]> {
    let normalized = value.trim();
    ensure!(normalized.len() == 64, "Invalid YARC key length: expected 64 hex characters");
    let key = const_hex::decode_to_array(normalized).context("Invalid YARC key")?;
    Ok(key)
}

async fn cache_remote_file(
    client: &reqwest::Client,
    url: &str,
    cache_dir: &Path,
    relative_path: &str,
    cancellation_token: &CancellationToken,
) -> Result<PathBuf> {
    let destination = cache_dir.join(relative_path);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .await
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    debug!(
        url,
        destination = %destination.display(),
        "Updating cached NewRepo file"
    );
    tokio::select! {
        _ = cancellation_token.cancelled() => {
            info!(url, "Cancelled while waiting to update NewRepo cache");
            bail!("Operation cancelled")
        },
        result = http_cache::update_file_cached(client, url, &destination, cache_dir, None) => {
            result.with_context(|| format!("Failed to update cache for {url}"))?;
        }
    }
    Ok(destination)
}

enum TransferAttemptError {
    Cancelled,
    Retryable { error: anyhow::Error, retry_after: Option<Duration> },
    Fatal(anyhow::Error),
}

enum StreamPipeError {
    PipeClosed,
    Transfer(anyhow::Error),
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(raw).ok()?;
    Some(date.duration_since(std::time::SystemTime::now()).unwrap_or_default())
}

fn retry_delay(
    tuning: TransferTuning,
    consecutive_failures: usize,
    retry_after: Option<Duration>,
) -> Result<Duration> {
    let shift = consecutive_failures.saturating_sub(1).min(10) as u32;
    let exponential =
        tuning.initial_retry_backoff.saturating_mul(1_u32 << shift).min(tuning.max_retry_backoff);
    let minimum = retry_after.unwrap_or_default();
    let limit = tuning.max_retry_backoff * 2;
    ensure!(
        minimum <= limit,
        "Server requested Retry-After of {minimum:?}, exceeding the {limit:?} retry limit; try \
         again later"
    );
    Ok(exponential.max(minimum))
}

#[derive(Default)]
struct PackageRetries {
    consecutive: usize,
    total: usize,
}

impl PackageRetries {
    fn next_delay(
        &mut self,
        tuning: TransferTuning,
        progressed: u64,
        retry_after: Option<Duration>,
    ) -> Result<Duration> {
        if progressed >= tuning.retry_reset_bytes {
            self.consecutive = 0;
        }
        ensure!(
            self.consecutive < tuning.max_retries && self.total < tuning.max_total_retries,
            "Retry budget exhausted after {} retries",
            self.total
        );
        let delay = retry_delay(tuning, self.consecutive + 1, retry_after)?;
        self.consecutive += 1;
        self.total += 1;
        Ok(delay)
    }
}

async fn sleep_before_retry(delay: Duration, cancellation_token: &CancellationToken) -> Result<()> {
    tokio::select! {
        _ = cancellation_token.cancelled() => bail!("Operation cancelled"),
        _ = tokio_time::sleep(delay) => Ok(()),
    }
}

async fn fetch_bytes_with_retries(
    client: &reqwest::Client,
    url: &str,
    tuning: TransferTuning,
    cancellation_token: &CancellationToken,
) -> Result<Vec<u8>> {
    let mut consecutive_failures = 0_usize;
    loop {
        let attempt = async {
            let response =
                send_with_timeout(client.get(url), url, tuning.stall_timeout, cancellation_token)
                    .await?;
            let status = response.status();
            if is_retryable_status(status) {
                let retry_after = parse_retry_after(response.headers());
                return Err(TransferAttemptError::Retryable {
                    error: anyhow!("Request to {url} returned HTTP {status}"),
                    retry_after,
                });
            }

            let response = response
                .error_for_status()
                .context("Request failed")
                .map_err(TransferAttemptError::Fatal)?;
            let mut buf = Vec::new();
            let mut stream = response.bytes_stream();
            let mut seen_first_chunk = false;
            while let Some(chunk) = read_next_chunk(
                &mut stream,
                tuning.stall_timeout,
                seen_first_chunk,
                cancellation_token,
            )
            .await?
            {
                seen_first_chunk = true;
                buf.extend_from_slice(&chunk);
            }
            Ok(buf)
        }
        .await;

        match attempt {
            Ok(buf) => return Ok(buf),
            Err(TransferAttemptError::Cancelled) => bail!("Operation cancelled"),
            Err(TransferAttemptError::Fatal(error)) => return Err(error),
            Err(TransferAttemptError::Retryable { error, retry_after }) => {
                consecutive_failures += 1;
                if consecutive_failures > tuning.max_retries {
                    return Err(error).with_context(|| {
                        format!(
                            "Request to {url} failed after {} retries",
                            consecutive_failures.saturating_sub(1)
                        )
                    });
                }
                let delay = retry_delay(tuning, consecutive_failures, retry_after)
                    .with_context(|| error.to_string())?;
                warn!(
                    url,
                    attempt = consecutive_failures,
                    max_retries = tuning.max_retries,
                    delay_ms = delay.as_millis() as u64,
                    error = error.as_ref() as &dyn Error,
                    "Retrying request"
                );
                sleep_before_retry(delay, cancellation_token).await?;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct PackageTransfer<'a> {
    client: &'a reqwest::Client,
    url: &'a str,
    tuning: TransferTuning,
}

async fn download_package_streamed(
    transfer: PackageTransfer<'_>,
    destination: &Path,
    yarc_key: [u8; 32],
    expected_bytes: u64,
    progress_tx: UnboundedSender<AppDownloadProgress>,
    cancellation_token: CancellationToken,
) -> Result<()> {
    let (writer, reader) = tokio::io::duplex(256 * 1024);
    let pipe_closed_token = CancellationToken::new();
    let stream_task = tokio::spawn(stream_package_to_pipe(
        transfer.client.clone(),
        transfer.url.to_string(),
        writer,
        progress_tx,
        expected_bytes,
        transfer.tuning,
        cancellation_token,
        pipe_closed_token.clone(),
    ));

    debug!("Starting streamed package extraction");
    let extract_result = YarcReader::new(yarc_key)
        .extract_to_directory(reader, destination)
        .await
        .context("Failed to extract YARC package");
    pipe_closed_token.cancel();
    let stream_result = stream_task.await.context("Transfer task failed to join")?;

    match (extract_result, stream_result) {
        (Ok(_), Ok(())) | (Ok(_), Err(StreamPipeError::PipeClosed)) => Ok(()),
        (_, Err(StreamPipeError::Transfer(error))) => Err(error),
        (Err(error), Ok(())) | (Err(error), Err(StreamPipeError::PipeClosed)) => Err(error),
    }
}

async fn download_package_staged(
    transfer: PackageTransfer<'_>,
    destination: &Path,
    total_bytes: u64,
    progress_tx: UnboundedSender<AppDownloadProgress>,
    cancellation_token: CancellationToken,
) -> Result<()> {
    ensure!(total_bytes > 0, "Package size must be greater than zero");
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .await
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }

    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(destination)
        .await
        .with_context(|| format!("Failed to create {}", destination.display()))?;
    file.set_len(total_bytes)
        .await
        .with_context(|| format!("Failed to preallocate {}", destination.display()))?;
    drop(file);

    let tuning = transfer.tuning;
    let url = transfer.url;
    let client = transfer.client;
    let ranges = staged_download_ranges_with_min_part(total_bytes, tuning.min_part_size);
    debug!(
        url,
        destination = %destination.display(),
        total_bytes,
        range_count = ranges.len(),
        "Downloading package with ranged staged transfer"
    );

    let downloaded_bytes = Arc::new(AtomicU64::new(0));
    let transfer_token = cancellation_token.child_token();
    let progress_token = CancellationToken::new();
    let progress_task = tokio::spawn(staged_progress_loop(
        downloaded_bytes.clone(),
        total_bytes,
        progress_tx,
        progress_token.clone(),
    ));

    let mut tasks = tokio::task::JoinSet::new();
    for range in ranges {
        tasks.spawn(download_staged_range(
            client.clone(),
            url.to_string(),
            destination.to_path_buf(),
            range,
            total_bytes,
            tuning,
            downloaded_bytes.clone(),
            transfer_token.clone(),
        ));
    }

    let mut result = Ok(());
    while let Some(task) = tasks.join_next().await {
        match task.context("Transfer task failed to join").and_then(|result| result) {
            Ok(()) => {}
            Err(error) if result.is_ok() => {
                result = Err(error);
                transfer_token.cancel();
                progress_token.cancel();
            }
            Err(_) => {}
        }
    }

    progress_token.cancel();
    let _ = progress_task.await;
    result?;

    let actual_len = fs::metadata(destination)
        .await
        .with_context(|| format!("Failed to read {}", destination.display()))?
        .len();
    ensure!(
        actual_len == total_bytes,
        "Downloaded package size mismatch: expected {total_bytes}, got {actual_len}"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct StagedRange {
    index: usize,
    start: u64,
    end: u64,
}

impl StagedRange {
    fn len(self) -> u64 {
        self.end - self.start + 1
    }

    fn subrange_from(self, offset: u64) -> Self {
        Self { index: self.index, start: self.start + offset, end: self.end }
    }

    fn header_value(self) -> String {
        format!("bytes={}-{}", self.start, self.end)
    }
}

#[cfg(test)]
fn staged_download_ranges(total_bytes: u64) -> Vec<StagedRange> {
    staged_download_ranges_with_min_part(total_bytes, STAGED_MIN_PART_SIZE)
}

fn staged_download_ranges_with_min_part(total_bytes: u64, min_part_size: u64) -> Vec<StagedRange> {
    let min_part_size = min_part_size.max(1);
    let max_parts = total_bytes.div_ceil(min_part_size).max(1) as usize;
    let part_count = STAGED_DOWNLOAD_WORKERS.min(max_parts).max(1);
    let part_size = total_bytes.div_ceil(part_count as u64);

    (0..part_count)
        .map(|index| {
            let start = index as u64 * part_size;
            let end = (start + part_size).min(total_bytes) - 1;
            StagedRange { index, start, end }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn download_staged_range(
    client: reqwest::Client,
    url: String,
    destination: PathBuf,
    range: StagedRange,
    total_bytes: u64,
    tuning: TransferTuning,
    downloaded_bytes: Arc<AtomicU64>,
    cancellation_token: CancellationToken,
) -> Result<()> {
    ensure_not_cancelled(&cancellation_token)?;

    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(&destination)
        .await
        .with_context(|| format!("Failed to open {}", destination.display()))?;

    let mut current_written = 0_u64;
    let mut retries = PackageRetries::default();

    while current_written < range.len() {
        let attempt_start_written = current_written;
        let subrange = range.subrange_from(current_written);
        file.seek(SeekFrom::Start(subrange.start))
            .await
            .with_context(|| format!("Failed to seek {}", destination.display()))?;

        let attempt_result = stream_staged_subrange_once(
            &client,
            &url,
            subrange,
            total_bytes,
            tuning,
            &mut file,
            &mut current_written,
            &downloaded_bytes,
            &cancellation_token,
        )
        .await;

        match attempt_result {
            Ok(()) => break,
            Err(TransferAttemptError::Cancelled) => {
                info!(
                    range_index = range.index,
                    written = current_written,
                    "Cancelled while downloading staged package range"
                );
                bail!("Operation cancelled");
            }
            Err(TransferAttemptError::Fatal(error)) => return Err(error),
            Err(TransferAttemptError::Retryable { error, retry_after }) => {
                if current_written >= range.len() {
                    debug!(
                        range_index = range.index,
                        bytes = current_written,
                        error = error.as_ref() as &dyn Error,
                        "Ignoring post-payload stream error after completing staged range"
                    );
                    break;
                }

                let delay = retries
                    .next_delay(tuning, current_written - attempt_start_written, retry_after)
                    .with_context(|| {
                        format!("Failed to download package range {}: {error:#}", range.index)
                    })?;
                warn!(
                    range_index = range.index,
                    offset = range.start + current_written,
                    end = range.end,
                    attempt = retries.consecutive,
                    max_retries = tuning.max_retries,
                    delay_ms = delay.as_millis() as u64,
                    error = error.as_ref() as &dyn Error,
                    "Retrying interrupted staged package range"
                );
                sleep_before_retry(delay, &cancellation_token).await?;
            }
        }
    }

    file.shutdown()
        .await
        .with_context(|| format!("Failed to flush package range {}", range.index))?;
    ensure!(
        current_written == range.len(),
        "Package range {} length mismatch: expected {}, got {}",
        range.index,
        range.len(),
        current_written
    );
    debug!(
        range_index = range.index,
        start = range.start,
        end = range.end,
        bytes = current_written,
        "Finished staged package range"
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stream_staged_subrange_once(
    client: &reqwest::Client,
    url: &str,
    subrange: StagedRange,
    total_bytes: u64,
    tuning: TransferTuning,
    file: &mut fs::File,
    current_written: &mut u64,
    downloaded_bytes: &AtomicU64,
    cancellation_token: &CancellationToken,
) -> std::result::Result<(), TransferAttemptError> {
    let response = send_with_timeout(
        client.get(url).header(reqwest::header::RANGE, subrange.header_value()),
        url,
        tuning.stall_timeout,
        cancellation_token,
    )
    .await?;

    let status = response.status();
    if is_retryable_status(status) {
        let retry_after = parse_retry_after(response.headers());
        return Err(TransferAttemptError::Retryable {
            error: anyhow!("Package range {} returned HTTP {}", subrange.index, status),
            retry_after,
        });
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(TransferAttemptError::Fatal(anyhow!(
            "Package range {} returned HTTP {}, expected 206 Partial Content",
            subrange.index,
            status
        )));
    }
    validate_content_range(response.headers(), subrange, total_bytes)
        .with_context(|| format!("Invalid Content-Range for package range {}", subrange.index))
        .map_err(TransferAttemptError::Fatal)?;

    let mut subrange_written = 0_u64;
    let mut stream = response.bytes_stream();
    let mut seen_first_chunk = false;
    loop {
        let maybe_chunk = read_next_chunk(
            &mut stream,
            tuning.stall_timeout,
            seen_first_chunk,
            cancellation_token,
        )
        .await?;
        let Some(chunk) = maybe_chunk else {
            break;
        };
        seen_first_chunk = true;

        if subrange_written + chunk.len() as u64 > subrange.len() {
            return Err(TransferAttemptError::Fatal(anyhow!(
                "Package range {} exceeded requested length",
                subrange.index
            )));
        }

        tokio::select! {
            _ = cancellation_token.cancelled() => {
                return Err(TransferAttemptError::Cancelled);
            }
            result = file.write_all(&chunk) => {
                result
                    .with_context(|| format!("Failed to write package range {}", subrange.index))
                    .map_err(TransferAttemptError::Fatal)?;
            }
        }

        let len = chunk.len() as u64;
        subrange_written += len;
        *current_written += len;
        downloaded_bytes.fetch_add(len, Ordering::Relaxed);
    }

    if subrange_written < subrange.len() {
        return Err(TransferAttemptError::Retryable {
            error: anyhow!(
                "Package range {} ended prematurely: expected {} bytes, got {}",
                subrange.index,
                subrange.len(),
                subrange_written
            ),
            retry_after: None,
        });
    }

    Ok(())
}

async fn staged_progress_loop(
    downloaded_bytes: Arc<AtomicU64>,
    total_bytes: u64,
    progress_tx: UnboundedSender<AppDownloadProgress>,
    cancellation_token: CancellationToken,
) -> Result<()> {
    let started_at = Instant::now();
    let mut speed_tracker = TransferSpeedTracker::new(SPEED_SAMPLE_WINDOW);
    loop {
        tokio::select! {
            _ = cancellation_token.cancelled() => break,
            _ = tokio_time::sleep(Duration::from_millis(STREAM_PROGRESS_INTERVAL_MILLIS as u64)) => {
                let bytes = downloaded_bytes.load(Ordering::Relaxed);
                let speed = speed_tracker.record(bytes, started_at.elapsed().as_millis());
                let _ = progress_tx.send(AppDownloadProgress::Transfer(TransferStats {
                    bytes,
                    total_bytes: Some(total_bytes),
                    speed,
                }));
                if bytes >= total_bytes {
                    break;
                }
            }
        }
    }

    let bytes = downloaded_bytes.load(Ordering::Relaxed);
    let speed = speed_tracker.record(bytes, started_at.elapsed().as_millis());
    let _ = progress_tx.send(AppDownloadProgress::Transfer(TransferStats {
        bytes,
        total_bytes: Some(total_bytes),
        speed,
    }));
    Ok(())
}

fn validate_content_range(
    headers: &reqwest::header::HeaderMap,
    range: StagedRange,
    total_bytes: u64,
) -> Result<()> {
    let value = headers
        .get(reqwest::header::CONTENT_RANGE)
        .ok_or_else(|| anyhow!("Missing Content-Range header in 206 Partial Content response"))?
        .to_str()
        .context("Content-Range header is not valid UTF-8")?;
    let expected = format!("bytes {}-{}/{}", range.start, range.end, total_bytes);
    ensure!(value == expected, "Content-Range mismatch: expected `{expected}`, got `{value}`");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stream_package_to_pipe(
    client: reqwest::Client,
    url: String,
    mut writer: DuplexStream,
    progress_tx: UnboundedSender<AppDownloadProgress>,
    expected_bytes: u64,
    tuning: TransferTuning,
    cancellation_token: CancellationToken,
    pipe_closed_token: CancellationToken,
) -> std::result::Result<(), StreamPipeError> {
    let mut downloaded_bytes = 0_u64;
    let mut total_bytes = expected_bytes;
    let started_at = Instant::now();
    let mut last_emit = 0_u128;
    let mut speed_tracker = TransferSpeedTracker::new(SPEED_SAMPLE_WINDOW);
    let mut seen_first_chunk = false;
    let mut announced_download = false;
    let mut retries = PackageRetries::default();

    let transfer_loop = async {
        loop {
            if total_bytes > 0 && downloaded_bytes >= total_bytes {
                break;
            }
            let attempt_start_bytes = downloaded_bytes;
            let attempt = async {
                let request = if downloaded_bytes == 0 {
                    client.get(&url)
                } else {
                    if total_bytes == 0 {
                        return Err(TransferAttemptError::Fatal(anyhow!(
                            "Cannot resume streamed package download without known total size"
                        )));
                    }
                    let subrange =
                        StagedRange { index: 0, start: downloaded_bytes, end: total_bytes - 1 };
                    client.get(&url).header(reqwest::header::RANGE, subrange.header_value())
                };

                let response =
                    send_with_timeout(request, &url, tuning.stall_timeout, &cancellation_token)
                        .await?;
                let status = response.status();
                if is_retryable_status(status) {
                    let retry_after = parse_retry_after(response.headers());
                    return Err(TransferAttemptError::Retryable {
                        error: anyhow!("Package request returned HTTP {status}"),
                        retry_after,
                    });
                }

                if downloaded_bytes == 0 {
                    if !status.is_success() {
                        return Err(TransferAttemptError::Fatal(anyhow!(
                            "Package request failed with HTTP {status}"
                        )));
                    }
                    let content_length = response.content_length();
                    debug!(
                        content_length,
                        expected_bytes, "Received streamed package response headers"
                    );
                    if let Some(cl) = content_length {
                        if total_bytes == 0 {
                            total_bytes = cl;
                        } else if cl != total_bytes {
                            return Err(TransferAttemptError::Fatal(anyhow!(
                                "Package size mismatch: expected {total_bytes}, got {cl}"
                            )));
                        }
                    }
                } else {
                    if status != reqwest::StatusCode::PARTIAL_CONTENT {
                        return Err(TransferAttemptError::Fatal(anyhow!(
                            "Streamed package resume returned HTTP {status}, expected 206 Partial \
                             Content"
                        )));
                    }
                    let subrange =
                        StagedRange { index: 0, start: downloaded_bytes, end: total_bytes - 1 };
                    validate_content_range(response.headers(), subrange, total_bytes)
                        .context("Invalid Content-Range while resuming streamed package")
                        .map_err(TransferAttemptError::Fatal)?;
                }

                if !announced_download {
                    announced_download = true;
                    send_status(&progress_tx, "Downloading package...");
                }

                let mut stream = response.bytes_stream();
                loop {
                    let maybe_chunk = read_next_chunk(
                        &mut stream,
                        tuning.stall_timeout,
                        seen_first_chunk,
                        &cancellation_token,
                    )
                    .await?;
                    let Some(chunk) = maybe_chunk else {
                        break;
                    };
                    if !seen_first_chunk {
                        seen_first_chunk = true;
                        debug!(
                            first_chunk_bytes = chunk.len(),
                            total_bytes, "Received first YARC bytes"
                        );
                    }
                    if total_bytes > 0 && downloaded_bytes + chunk.len() as u64 > total_bytes {
                        return Err(TransferAttemptError::Fatal(anyhow!(
                            "Streamed package exceeded expected size of {total_bytes} bytes"
                        )));
                    }

                    let write_result = tokio::select! {
                        biased;
                        _ = cancellation_token.cancelled() => {
                            return Err(TransferAttemptError::Cancelled);
                        }
                        result = writer.write_all(&chunk) => result,
                    };
                    if write_result.is_err() {
                        return Ok(false);
                    }

                    downloaded_bytes += chunk.len() as u64;

                    let elapsed_millis = started_at.elapsed().as_millis();
                    if elapsed_millis.saturating_sub(last_emit) >= STREAM_PROGRESS_INTERVAL_MILLIS {
                        let speed = speed_tracker.record(downloaded_bytes, elapsed_millis);
                        let _ = progress_tx.send(AppDownloadProgress::Transfer(TransferStats {
                            bytes: downloaded_bytes,
                            total_bytes: (total_bytes > 0).then_some(total_bytes),
                            speed,
                        }));
                        last_emit = elapsed_millis;
                    }
                }

                if total_bytes > 0 && downloaded_bytes < total_bytes {
                    return Err(TransferAttemptError::Retryable {
                        error: anyhow!(
                            "Streamed package ended prematurely: expected {total_bytes} bytes, \
                             got {downloaded_bytes}"
                        ),
                        retry_after: None,
                    });
                }

                Ok(true)
            }
            .await;

            match attempt {
                Ok(true) => break,
                Ok(false) => return Err(StreamPipeError::PipeClosed),
                Err(TransferAttemptError::Cancelled) => {
                    info!(downloaded_bytes, total_bytes, "Cancelled while streaming YARC package");
                    return Err(StreamPipeError::Transfer(anyhow!("Operation cancelled")));
                }
                Err(TransferAttemptError::Fatal(error)) => {
                    return Err(StreamPipeError::Transfer(error));
                }
                Err(TransferAttemptError::Retryable { error, retry_after }) => {
                    if total_bytes > 0 && downloaded_bytes >= total_bytes {
                        debug!(
                            downloaded_bytes,
                            total_bytes,
                            error = error.as_ref() as &dyn Error,
                            "Ignoring post-payload stream error after receiving full streamed \
                             package"
                        );
                        break;
                    }

                    let delay = retries
                        .next_delay(tuning, downloaded_bytes - attempt_start_bytes, retry_after)
                        .with_context(|| format!("Failed to stream package: {error:#}"))
                        .map_err(StreamPipeError::Transfer)?;
                    warn!(
                        offset = downloaded_bytes,
                        total_bytes,
                        attempt = retries.consecutive,
                        max_retries = tuning.max_retries,
                        delay_ms = delay.as_millis() as u64,
                        error = error.as_ref() as &dyn Error,
                        "Reconnecting interrupted streamed package download"
                    );
                    if let Err(cancel_err) = sleep_before_retry(delay, &cancellation_token).await {
                        return Err(StreamPipeError::Transfer(cancel_err));
                    }
                }
            }
        }

        let final_speed = speed_tracker.record(downloaded_bytes, started_at.elapsed().as_millis());
        let _ = progress_tx.send(AppDownloadProgress::Transfer(TransferStats {
            bytes: downloaded_bytes,
            total_bytes: (total_bytes > 0).then_some(total_bytes),
            speed: final_speed,
        }));
        debug!(downloaded_bytes, total_bytes, "Finished streaming YARC package");
        writer
            .shutdown()
            .await
            .context("Failed to finalize YARC package stream")
            .map_err(StreamPipeError::Transfer)?;
        Ok(())
    };

    tokio::select! {
        biased;
        _ = pipe_closed_token.cancelled() => Err(StreamPipeError::PipeClosed),
        result = transfer_loop => result,
    }
}

async fn read_next_chunk<S, B>(
    stream: &mut S,
    stall_timeout: Duration,
    seen_first_chunk: bool,
    cancellation_token: &CancellationToken,
) -> std::result::Result<Option<B>, TransferAttemptError>
where
    S: futures::Stream<Item = reqwest::Result<B>> + Unpin,
    B: std::ops::Deref<Target = [u8]>,
{
    let next_chunk = stream.next();
    tokio::pin!(next_chunk);
    let slow_warning = tokio_time::sleep(SLOW_NETWORK_WARNING_THRESHOLD);
    tokio::pin!(slow_warning);
    let timeout = tokio_time::sleep(stall_timeout);
    tokio::pin!(timeout);
    let mut warned_slow = false;

    loop {
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                return Err(TransferAttemptError::Cancelled);
            }
            chunk = &mut next_chunk => {
                return match chunk {
                    Some(Ok(bytes)) => Ok(Some(bytes)),
                    Some(Err(err)) => Err(TransferAttemptError::Retryable {
                        error: anyhow!(err).context("Failed to stream package chunk"),
                        retry_after: None,
                    }),
                    None => Ok(None),
                };
            }
            _ = &mut timeout => {
                return Err(TransferAttemptError::Retryable {
                    error: anyhow!(
                        "Timed out after {}ms waiting for package stream data",
                        stall_timeout.as_millis()
                    ),
                    retry_after: None,
                });
            }
            _ = &mut slow_warning, if !warned_slow => {
                warned_slow = true;
                warn!(
                    waiting_for = if seen_first_chunk { "YARC chunk" } else { "first YARC byte" },
                    wait_ms = SLOW_NETWORK_WARNING_THRESHOLD.as_millis() as u64,
                    "YARC stream is slow"
                );
            }
        }
    }
}

fn classify_send_error(err: reqwest::Error, url: &str) -> TransferAttemptError {
    let is_permanent = err.is_builder() || err.is_redirect();
    let error = anyhow!(err).context(format!("Request to {url} failed"));
    if is_permanent {
        TransferAttemptError::Fatal(error)
    } else {
        TransferAttemptError::Retryable { error, retry_after: None }
    }
}

async fn send_with_timeout(
    request: reqwest::RequestBuilder,
    url: &str,
    stall_timeout: Duration,
    cancellation_token: &CancellationToken,
) -> std::result::Result<reqwest::Response, TransferAttemptError> {
    let response = request.send();
    tokio::pin!(response);
    let slow_warning = tokio_time::sleep(SLOW_NETWORK_WARNING_THRESHOLD);
    tokio::pin!(slow_warning);
    let timeout = tokio_time::sleep(stall_timeout);
    tokio::pin!(timeout);
    let mut warned_slow = false;

    loop {
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                info!(url, "Cancelled while waiting for response headers");
                return Err(TransferAttemptError::Cancelled);
            }
            result = &mut response => {
                return result.map_err(|err| classify_send_error(err, url));
            }
            _ = &mut timeout => {
                return Err(TransferAttemptError::Retryable {
                    error: anyhow!(
                        "Timed out after {}ms waiting for response headers from {url}",
                        stall_timeout.as_millis()
                    ),
                    retry_after: None,
                });
            }
            _ = &mut slow_warning, if !warned_slow => {
                warned_slow = true;
                warn!(
                    url,
                    wait_ms = SLOW_NETWORK_WARNING_THRESHOLD.as_millis() as u64,
                    "Still waiting for response headers"
                );
            }
        }
    }
}

fn send_status(progress_tx: &UnboundedSender<AppDownloadProgress>, status: impl Into<String>) {
    let _ = progress_tx.send(AppDownloadProgress::Status(status.into()));
}

fn ensure_not_cancelled(cancellation_token: &CancellationToken) -> Result<()> {
    ensure!(!cancellation_token.is_cancelled(), "Operation cancelled");
    Ok(())
}

fn create_temp_dir(destination_parent: &Path, app_full_name: &str) -> Result<TempDir> {
    tempfile::Builder::new()
        .prefix(&format!(".{}.newrepo-", sanitize_filename::sanitize(app_full_name)))
        .tempdir_in(destination_parent)
        .with_context(|| {
            format!("Failed to create temporary directory in {}", destination_parent.display())
        })
}

async fn replace_directory(temp_dir: &Path, destination_dir: &Path) -> Result<()> {
    if destination_dir.exists() {
        remove_existing_path(destination_dir).await?;
    }

    fs::rename(temp_dir, destination_dir).await.with_context(|| {
        format!("Failed to replace {} with {}", destination_dir.display(), temp_dir.display())
    })?;
    Ok(())
}

async fn cleanup_temp_dir(temp_dir: &Path) -> Result<()> {
    if temp_dir.exists() {
        fs::remove_dir_all(temp_dir)
            .await
            .with_context(|| format!("Failed to remove {}", temp_dir.display()))?;
    }
    Ok(())
}

async fn remove_existing_path(path: &Path) -> Result<()> {
    let metadata =
        fs::metadata(path).await.with_context(|| format!("Failed to read {}", path.display()))?;
    if metadata.is_dir() {
        fs::remove_dir_all(path)
            .await
            .with_context(|| format!("Failed to remove {}", path.display()))?;
    } else {
        fs::remove_file(path)
            .await
            .with_context(|| format!("Failed to remove {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_release() -> AppRelease {
        AppRelease {
            app_name: "Sample App".to_string(),
            release_name: "Sample Release".to_string(),
            package_name: "mr.com.example.sample".to_string(),
            version_code: "123".to_string(),
            megabytes: "321.5".to_string(),
            apk_name: "sample.apk".to_string(),
            apk_size: 123_456,
            last_modified_time: 1_700_000_000,
            manifest_hash: "a".repeat(64),
        }
    }

    #[tokio::test]
    async fn failed_catalog_refresh_retains_key_and_release_index() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let server = MockServer::start().await;
        Mock::given(method("HEAD"))
            .respond_with(
                ResponseTemplate::new(200).insert_header("x-yaas-key", const_hex::encode([8; 32])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("invalid catalog"))
            .mount(&server)
            .await;
        let repo = NewRepo::new(server.uri());
        let release = sample_release();
        repo.update_index(std::slice::from_ref(&release), [7; 32]).await;
        let dir = tempfile::tempdir().unwrap();
        assert!(
            repo.load_app_list(dir.path(), &reqwest::Client::new(), CancellationToken::new())
                .await
                .is_err()
        );
        assert_eq!(repo.current_key().await, Some([7; 32]));
        assert_eq!(
            repo.release_for_download(&release.release_name).await,
            Some((release, [7; 32]))
        );
    }

    #[test]
    fn maps_app_release_to_cloud_app() {
        let app = cloud_app_from_release(&sample_release()).expect("map release");
        assert_eq!(app.app_name, "Sample App");
        assert_eq!(app.full_name, "Sample Release");
        assert_eq!(app.package_name, "mr.com.example.sample");
        assert_eq!(app.true_package_name, "com.example.sample");
        assert_eq!(app.version_code, 123);
        assert_eq!(app.last_updated, "2023-11-14 22:13 UTC");
        assert_eq!(app.size, 321_500_000);
    }

    #[test]
    fn staged_ranges_use_single_part_below_min_size() {
        let ranges = staged_download_ranges(STAGED_MIN_PART_SIZE - 1);

        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges[0].end, STAGED_MIN_PART_SIZE - 2);
    }

    #[test]
    fn staged_ranges_cap_part_count_to_workers() {
        let total_bytes = STAGED_MIN_PART_SIZE * 10;
        let ranges = staged_download_ranges(total_bytes);

        assert_eq!(ranges.len(), STAGED_DOWNLOAD_WORKERS);
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges.last().expect("last range").end, total_bytes - 1);
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].end + 1, pair[1].start);
        }
    }

    fn fast_test_tuning(max_retries: usize) -> TransferTuning {
        TransferTuning {
            max_retries,
            max_total_retries: 16,
            initial_retry_backoff: Duration::from_millis(5),
            max_retry_backoff: Duration::from_millis(20),
            stall_timeout: Duration::from_secs(5),
            retry_reset_bytes: 256,
            min_part_size: 512,
        }
    }

    #[test]
    fn package_retries_reset_backoff_but_not_total_budget() {
        let mut tuning = fast_test_tuning(2);
        tuning.max_total_retries = 3;
        let mut retries = PackageRetries::default();
        let first = tuning.initial_retry_backoff;
        assert_eq!(retries.next_delay(tuning, 0, None).unwrap(), first);
        assert_eq!(
            retries.next_delay(tuning, tuning.retry_reset_bytes - 1, None).unwrap(),
            first * 2
        );
        assert!(retries.next_delay(tuning, 0, None).is_err());
        assert_eq!(retries.next_delay(tuning, tuning.retry_reset_bytes, None).unwrap(), first);
        assert!(retries.next_delay(tuning, tuning.retry_reset_bytes, None).is_err());
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        use reqwest::header::{HeaderMap, RETRY_AFTER};
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "7".parse().unwrap());
        let tuning = TransferTuning::default();
        assert_eq!(
            retry_delay(tuning, 1, parse_retry_after(&headers)).unwrap(),
            Duration::from_secs(7)
        );
        let future = std::time::SystemTime::now() + Duration::from_secs(60);
        headers.insert(RETRY_AFTER, httpdate::fmt_http_date(future).parse().unwrap());
        let delay = parse_retry_after(&headers).unwrap();
        assert!((55..=60).contains(&delay.as_secs()));
        headers.insert(RETRY_AFTER, "Sun, 06 Nov 1994 08:49:37 GMT".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));
    }

    #[tokio::test]
    async fn long_retry_after_does_not_trigger_early_request() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "120"))
            .expect(1)
            .mount(&server)
            .await;
        let error = fetch_bytes_with_retries(
            &reqwest::Client::new(),
            &server.uri(),
            fast_test_tuning(2),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("Retry-After"));
    }

    #[tokio::test]
    async fn cancellation_interrupts_retry_backoff() {
        let token = CancellationToken::new();
        let sleep = sleep_before_retry(Duration::from_secs(60), &token);
        tokio::pin!(sleep);
        assert!(futures::poll!(&mut sleep).is_pending());
        token.cancel();
        assert!(tokio_time::timeout(Duration::from_secs(1), sleep).await.unwrap().is_err());
    }

    #[tokio::test]
    async fn stalled_key_requests_fall_back_to_cached_key() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let server = MockServer::start().await;
        let key = [7; 32];
        let list = AppList {
            schema_version: yarc::app_list::APP_LIST_SCHEMA_VERSION,
            generated_at: 1,
            releases: vec![sample_release()],
        };
        let bytes = list.to_yarc(Vec::new(), key, 12).await.unwrap().out;
        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .expect(3)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
            .expect(1)
            .mount(&server)
            .await;
        let mut tuning = fast_test_tuning(5);
        tuning.stall_timeout = Duration::from_millis(80);
        let repo = NewRepo::new(server.uri()).with_tuning(tuning);
        repo.update_index(&[], key).await;
        let dir = tempfile::tempdir().unwrap();
        let result = tokio_time::timeout(
            Duration::from_secs(2),
            repo.load_app_list(dir.path(), &reqwest::Client::new(), CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.apps.len(), 1);
    }

    #[tokio::test]
    async fn fatal_second_range_cancels_stalled_first_range() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::header};
        let server = MockServer::start().await;
        Mock::given(header("range", "bytes=0-511"))
            .respond_with(ResponseTemplate::new(206).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        Mock::given(header("range", "bytes=512-1023"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let transfer = PackageTransfer {
            client: &reqwest::Client::new(),
            url: &server.uri(),
            tuning: fast_test_tuning(2),
        };
        let error = tokio_time::timeout(
            Duration::from_secs(2),
            download_package_staged(
                transfer,
                &dir.path().join("package"),
                1024,
                tx,
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.to_string().contains("404"), "{error:#}");
    }

    struct BuiltRelease {
        release: AppRelease,
        key: [u8; 32],
        manifest_hash: String,
        manifest_yarc: Vec<u8>,
        blob_id: String,
        blob_yarc: Vec<u8>,
    }

    async fn build_yarc_release(
        release_name: &str,
        key: [u8; 32],
        files: &[(&str, &[u8])],
    ) -> BuiltRelease {
        use sha2::{Digest as _, Sha256};
        use yarc::container::{CompressionScheme, YarcWriter};

        let src = tempfile::tempdir().unwrap();
        for (rel_path, contents) in files {
            let full = src.path().join(rel_path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).await.unwrap();
            }
            fs::write(&full, contents).await.unwrap();
        }

        let writer = YarcWriter::new(key, 12);
        let archived = writer
            .archive_directory_with_compression(src.path(), Vec::new(), CompressionScheme::Zstd)
            .await
            .unwrap();
        let manifest = ReleaseManifest::build(
            release_name,
            "com.example.sample",
            src.path(),
            &archived.summary,
        )
        .await
        .unwrap();
        let manifest_yarc = manifest.to_yarc(Vec::new(), key, 12).await.unwrap().out;
        let manifest_hash = const_hex::encode(Sha256::digest(&manifest_yarc));
        let blob_id = manifest.yarc_id.clone();

        let release = AppRelease {
            app_name: "Sample App".to_string(),
            release_name: release_name.to_string(),
            package_name: "com.example.sample".to_string(),
            version_code: "123".to_string(),
            megabytes: "1.0".to_string(),
            apk_name: "sample.apk".to_string(),
            apk_size: 1024,
            last_modified_time: 1_700_000_000,
            manifest_hash: manifest_hash.clone(),
        };

        BuiltRelease {
            release,
            key,
            manifest_hash,
            manifest_yarc,
            blob_id,
            blob_yarc: archived.out,
        }
    }

    fn parse_byte_range_header(header: &str, total_len: usize) -> (usize, usize) {
        let spec = header.strip_prefix("bytes=").expect("bytes= prefix");
        let (start_str, end_str) = spec.split_once('-').expect("range dash");
        let start: usize = start_str.parse().unwrap();
        let end: usize = if end_str.is_empty() {
            total_len - 1
        } else {
            end_str.parse::<usize>().unwrap().min(total_len - 1)
        };
        (start, end)
    }

    async fn read_http_request(
        socket: &mut tokio::net::TcpStream,
    ) -> Option<(String, Option<String>)> {
        use tokio::io::AsyncReadExt as _;

        let mut raw = Vec::new();
        let mut buf = [0_u8; 1024];
        while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = socket.read(&mut buf).await.ok()?;
            if n == 0 {
                return None;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        let text = String::from_utf8_lossy(&raw);
        let mut lines = text.lines();
        let request_line = lines.next()?;
        let path = request_line.split_whitespace().nth(1)?.to_string();
        let mut range = None;
        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("range")
            {
                range = Some(value.trim().to_string());
            }
        }
        Some((path, range))
    }

    #[tokio::test]
    async fn staged_and_streamed_modes_reconnect_on_transient_502_and_midstream_drops() {
        use tokio::io::AsyncWriteExt as _;

        let payload = (0..3000_u32).map(|i| ((i * 7) % 253) as u8).collect::<Vec<_>>();
        let built =
            build_yarc_release("Reconnect App v1+1", [17; 32], &[("game.apk", &payload)]).await;

        for mode in [DownloadMode::Staged, DownloadMode::Streamed] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let manifest_attempts = Arc::new(AtomicU64::new(0));
            let blob_attempts = Arc::new(AtomicU64::new(0));
            let recorded_ranges = Arc::new(std::sync::Mutex::new(Vec::<(usize, usize)>::new()));

            let server_manifest_path = format!("/manifest/{}", built.manifest_hash);
            let server_blob_path = format!("/blob/{}", built.blob_id);
            let manifest_bytes = built.manifest_yarc.clone();
            let blob_bytes = built.blob_yarc.clone();
            let manifest_calls = manifest_attempts.clone();
            let attempts = blob_attempts.clone();
            let ranges_log = recorded_ranges.clone();

            let server_task = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let manifest_path = server_manifest_path.clone();
                    let blob_path = server_blob_path.clone();
                    let manifest_bytes = manifest_bytes.clone();
                    let blob_bytes = blob_bytes.clone();
                    let manifest_calls = manifest_calls.clone();
                    let attempts = attempts.clone();
                    let ranges_log = ranges_log.clone();
                    tokio::spawn(async move {
                        let Some((path, range_hdr)) = read_http_request(&mut socket).await else {
                            return;
                        };
                        if path == manifest_path {
                            let call = manifest_calls.fetch_add(1, Ordering::SeqCst);
                            if call == 0 {
                                let _ = socket
                                    .write_all(
                                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 19\r\nConnection: close\r\n\r\nService Unavailable",
                                    )
                                    .await;
                                return;
                            }
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: \
                                 close\r\n\r\n",
                                manifest_bytes.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&manifest_bytes).await;
                        } else if path == blob_path {
                            let call = attempts.fetch_add(1, Ordering::SeqCst);
                            if call == 0 {
                                let _ = socket
                                    .write_all(
                                        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 11\r\nConnection: close\r\n\r\nBad Gateway",
                                    )
                                    .await;
                                return;
                            }

                            let total = blob_bytes.len();
                            if let Some(range_hdr) = range_hdr {
                                let (start, end) = parse_byte_range_header(&range_hdr, total);
                                let slice = &blob_bytes[start..=end];
                                let header = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Length: \
                                     {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: \
                                     close\r\n\r\n",
                                    slice.len(),
                                    start,
                                    end,
                                    total
                                );
                                let _ = socket.write_all(header.as_bytes()).await;
                                if call == 1 {
                                    let cut = (slice.len() / 2).max(1);
                                    ranges_log.lock().unwrap().push((start, start + cut - 1));
                                    let _ = socket.write_all(&slice[..cut]).await;
                                } else {
                                    ranges_log.lock().unwrap().push((start, end));
                                    let _ = socket.write_all(slice).await;
                                }
                            } else {
                                let header = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: \
                                     close\r\n\r\n",
                                    total
                                );
                                let _ = socket.write_all(header.as_bytes()).await;
                                if call == 1 {
                                    let cut = (total / 2).max(1);
                                    ranges_log.lock().unwrap().push((0, cut - 1));
                                    let _ = socket.write_all(&blob_bytes[..cut]).await;
                                } else {
                                    ranges_log.lock().unwrap().push((0, total - 1));
                                    let _ = socket.write_all(&blob_bytes).await;
                                }
                            }
                        }
                    });
                }
            });

            let mut tuning = fast_test_tuning(3);
            tuning.min_part_size = 1024 * 1024;
            let repo = NewRepo::new(base_url).with_tuning(tuning);
            repo.update_index(std::slice::from_ref(&built.release), built.key).await;

            let downloads_root = tempfile::tempdir().unwrap();
            let dst_dir = downloads_root.path().join(&built.release.release_name);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

            let result = repo
                .download_app(
                    &built.release.release_name,
                    &dst_dir,
                    &reqwest::Client::new(),
                    mode,
                    tx,
                    CancellationToken::new(),
                )
                .await
                .unwrap();

            assert!(!result.skipped);
            assert_eq!(manifest_attempts.load(Ordering::SeqCst), 2);
            assert_eq!(blob_attempts.load(Ordering::SeqCst), 3);
            assert_eq!(fs::read(dst_dir.join("game.apk")).await.unwrap(), payload);

            let segments = recorded_ranges.lock().unwrap().clone();
            assert_eq!(segments.len(), 2);
            assert_eq!(segments[0].0, 0);
            assert_eq!(segments[0].1 + 1, segments[1].0);
            assert_eq!(segments[1].1, built.blob_yarc.len() - 1);

            server_task.abort();
        }
    }

    #[tokio::test]
    async fn multipart_staged_download_resumes_interrupted_subranges() {
        use std::collections::HashSet;

        use tokio::io::AsyncWriteExt as _;

        let payload = (0..6000_u32).map(|i| ((i * 13 + 5) % 251) as u8).collect::<Vec<_>>();
        let built =
            build_yarc_release("Multipart App v1+1", [23; 32], &[("game.apk", &payload)]).await;
        assert!(built.blob_yarc.len() >= STAGED_DOWNLOAD_WORKERS * 8);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let blob_attempts = Arc::new(AtomicU64::new(0));
        let dropped_starts = Arc::new(std::sync::Mutex::new(HashSet::<usize>::new()));

        let server_manifest_path = format!("/manifest/{}", built.manifest_hash);
        let server_blob_path = format!("/blob/{}", built.blob_id);
        let manifest_bytes = built.manifest_yarc.clone();
        let blob_bytes = built.blob_yarc.clone();
        let attempts = blob_attempts.clone();
        let dropped = dropped_starts.clone();

        let server_task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let manifest_path = server_manifest_path.clone();
                let blob_path = server_blob_path.clone();
                let manifest_bytes = manifest_bytes.clone();
                let blob_bytes = blob_bytes.clone();
                let attempts = attempts.clone();
                let dropped = dropped.clone();
                tokio::spawn(async move {
                    let Some((path, range_hdr)) = read_http_request(&mut socket).await else {
                        return;
                    };
                    if path == manifest_path {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            manifest_bytes.len()
                        );
                        let _ = socket.write_all(header.as_bytes()).await;
                        let _ = socket.write_all(&manifest_bytes).await;
                    } else if path == blob_path {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        let total = blob_bytes.len();
                        let range_hdr = range_hdr.expect("staged mode always sends Range");
                        let (start, end) = parse_byte_range_header(&range_hdr, total);
                        let slice = &blob_bytes[start..=end];
                        let header = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: \
                             bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            start,
                            end,
                            total
                        );
                        let _ = socket.write_all(header.as_bytes()).await;
                        let should_drop_halfway = dropped.lock().unwrap().insert(end);
                        if should_drop_halfway && slice.len() > 4 {
                            let cut = slice.len() / 2;
                            let _ = socket.write_all(&slice[..cut]).await;
                        } else {
                            let _ = socket.write_all(slice).await;
                        }
                    }
                });
            }
        });

        let mut tuning = fast_test_tuning(3);
        tuning.min_part_size = (built.blob_yarc.len() / STAGED_DOWNLOAD_WORKERS).max(1) as u64;
        let repo = NewRepo::new(base_url).with_tuning(tuning);
        repo.update_index(std::slice::from_ref(&built.release), built.key).await;

        let downloads_root = tempfile::tempdir().unwrap();
        let dst_dir = downloads_root.path().join(&built.release.release_name);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        let result = repo
            .download_app(
                &built.release.release_name,
                &dst_dir,
                &reqwest::Client::new(),
                DownloadMode::Staged,
                tx,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(!result.skipped);
        assert!(blob_attempts.load(Ordering::SeqCst) >= (STAGED_DOWNLOAD_WORKERS as u64) * 2);
        assert_eq!(fs::read(dst_dir.join("game.apk")).await.unwrap(), payload);

        server_task.abort();
    }

    #[tokio::test]
    async fn streamed_and_staged_recover_from_stall_timeout_and_post_payload_drop() {
        use tokio::io::AsyncWriteExt as _;

        let payload = (0..2500_u32).map(|i| ((i * 11) % 251) as u8).collect::<Vec<_>>();
        let built = build_yarc_release("Stall App v1+1", [31; 32], &[("game.apk", &payload)]).await;

        for mode in [DownloadMode::Staged, DownloadMode::Streamed] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let blob_attempts = Arc::new(AtomicU64::new(0));

            let server_manifest_path = format!("/manifest/{}", built.manifest_hash);
            let server_blob_path = format!("/blob/{}", built.blob_id);
            let manifest_bytes = built.manifest_yarc.clone();
            let blob_bytes = built.blob_yarc.clone();
            let attempts = blob_attempts.clone();

            let server_task = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let manifest_path = server_manifest_path.clone();
                    let blob_path = server_blob_path.clone();
                    let manifest_bytes = manifest_bytes.clone();
                    let blob_bytes = blob_bytes.clone();
                    let attempts = attempts.clone();
                    tokio::spawn(async move {
                        let Some((path, range_hdr)) = read_http_request(&mut socket).await else {
                            return;
                        };
                        if path == manifest_path {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: \
                                 close\r\n\r\n",
                                manifest_bytes.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&manifest_bytes).await;
                        } else if path == blob_path {
                            let call = attempts.fetch_add(1, Ordering::SeqCst);
                            let total = blob_bytes.len();
                            let (start, end, is_ranged) = match range_hdr {
                                Some(hdr) => {
                                    let (s, e) = parse_byte_range_header(&hdr, total);
                                    assert!(s <= e, "client sent inverted range: {hdr}");
                                    (s, e, true)
                                }
                                None => (0, total - 1, false),
                            };
                            let slice = &blob_bytes[start..=end];

                            if call == 0 {
                                let header = if is_ranged {
                                    format!(
                                        "HTTP/1.1 206 Partial Content\r\nContent-Length: \
                                         {}\r\nContent-Range: bytes {}-{}/{}\r\n\r\n",
                                        slice.len(),
                                        start,
                                        end,
                                        total
                                    )
                                } else {
                                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", total)
                                };
                                let _ = socket.write_all(header.as_bytes()).await;
                                let cut = slice.len() / 2;
                                let _ = socket.write_all(&slice[..cut]).await;
                                // Stall without closing socket so stall_timeout triggers reconnect.
                                tokio_time::sleep(Duration::from_secs(10)).await;
                            } else {
                                // Send chunked 206 response with all remaining payload bytes,
                                // then drop connection BEFORE final `0\r\n\r\n` terminator.
                                let header = format!(
                                    "HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: \
                                     chunked\r\nContent-Range: bytes {}-{}/{}\r\nConnection: \
                                     close\r\n\r\n{:X}\r\n",
                                    start,
                                    end,
                                    total,
                                    slice.len()
                                );
                                let _ = socket.write_all(header.as_bytes()).await;
                                let _ = socket.write_all(slice).await;
                                let _ = socket.write_all(b"\r\n").await;
                            }
                        }
                    });
                }
            });

            let mut tuning = fast_test_tuning(2);
            tuning.min_part_size = 1024 * 1024;
            tuning.stall_timeout = Duration::from_millis(40);
            let repo = NewRepo::new(base_url).with_tuning(tuning);
            repo.update_index(std::slice::from_ref(&built.release), built.key).await;

            let downloads_root = tempfile::tempdir().unwrap();
            let dst_dir = downloads_root.path().join(&built.release.release_name);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

            let result = repo
                .download_app(
                    &built.release.release_name,
                    &dst_dir,
                    &reqwest::Client::new(),
                    mode,
                    tx,
                    CancellationToken::new(),
                )
                .await
                .unwrap();

            assert!(!result.skipped);
            assert_eq!(blob_attempts.load(Ordering::SeqCst), 2);
            assert_eq!(fs::read(dst_dir.join("game.apk")).await.unwrap(), payload);

            server_task.abort();
        }
    }

    #[tokio::test]
    async fn streamed_corrupt_archive_aborts_stalled_transfer_immediately() {
        use tokio::io::AsyncWriteExt as _;

        let built =
            build_yarc_release("Corrupt App v1+1", [41; 32], &[("game.apk", b"hello")]).await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_manifest_path = format!("/manifest/{}", built.manifest_hash);
        let server_blob_path = format!("/blob/{}", built.blob_id);
        let manifest_bytes = built.manifest_yarc.clone();
        let total_len = built.blob_yarc.len();

        let server_task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let manifest_path = server_manifest_path.clone();
                let blob_path = server_blob_path.clone();
                let manifest_bytes = manifest_bytes.clone();
                tokio::spawn(async move {
                    let Some((path, _)) = read_http_request(&mut socket).await else {
                        return;
                    };
                    if path == manifest_path {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            manifest_bytes.len()
                        );
                        let _ = socket.write_all(header.as_bytes()).await;
                        let _ = socket.write_all(&manifest_bytes).await;
                    } else if path == blob_path {
                        let header =
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\n\r\n");
                        let _ = socket.write_all(header.as_bytes()).await;
                        let _ = socket.write_all(&[0xFF; 64]).await;
                        tokio_time::sleep(Duration::from_secs(60)).await;
                    }
                });
            }
        });

        let mut tuning = fast_test_tuning(3);
        tuning.stall_timeout = Duration::from_secs(30);
        let repo = NewRepo::new(base_url).with_tuning(tuning);
        repo.update_index(std::slice::from_ref(&built.release), built.key).await;

        let downloads_root = tempfile::tempdir().unwrap();
        let dst_dir = downloads_root.path().join(&built.release.release_name);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        let err = tokio_time::timeout(
            Duration::from_secs(2),
            repo.download_app(
                &built.release.release_name,
                &dst_dir,
                &reqwest::Client::new(),
                DownloadMode::Streamed,
                tx,
                CancellationToken::new(),
            ),
        )
        .await
        .expect("corrupt streamed extraction should not wait for stall_timeout")
        .unwrap_err();

        let msg = format!("{err:#}");
        assert!(msg.contains("Failed to extract YARC package"), "unexpected error: {msg}");

        server_task.abort();
    }

    #[tokio::test]
    async fn missing_content_range_and_non_206_resume_fail_fast() {
        use tokio::io::AsyncWriteExt as _;

        let payload = (0..2000_u32).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let built =
            build_yarc_release("Fatal Range App v1+1", [53; 32], &[("game.apk", &payload)]).await;

        // 1. Staged mode rejects 206 Partial Content missing Content-Range without retrying.
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let blob_attempts = Arc::new(AtomicU64::new(0));
            let server_manifest_path = format!("/manifest/{}", built.manifest_hash);
            let server_blob_path = format!("/blob/{}", built.blob_id);
            let manifest_bytes = built.manifest_yarc.clone();
            let blob_bytes = built.blob_yarc.clone();
            let attempts = blob_attempts.clone();

            let server_task = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let manifest_path = server_manifest_path.clone();
                    let blob_path = server_blob_path.clone();
                    let manifest_bytes = manifest_bytes.clone();
                    let blob_bytes = blob_bytes.clone();
                    let attempts = attempts.clone();
                    tokio::spawn(async move {
                        let Some((path, _)) = read_http_request(&mut socket).await else {
                            return;
                        };
                        if path == manifest_path {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: \
                                 close\r\n\r\n",
                                manifest_bytes.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&manifest_bytes).await;
                        } else if path == blob_path {
                            attempts.fetch_add(1, Ordering::SeqCst);
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: \
                                 {}\r\nConnection: close\r\n\r\n",
                                blob_bytes.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&blob_bytes).await;
                        }
                    });
                }
            });

            let mut tuning = fast_test_tuning(3);
            tuning.min_part_size = 1024 * 1024;
            let repo = NewRepo::new(base_url).with_tuning(tuning);
            repo.update_index(std::slice::from_ref(&built.release), built.key).await;

            let downloads_root = tempfile::tempdir().unwrap();
            let dst_dir = downloads_root.path().join(&built.release.release_name);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

            let err = repo
                .download_app(
                    &built.release.release_name,
                    &dst_dir,
                    &reqwest::Client::new(),
                    DownloadMode::Staged,
                    tx,
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();

            assert_eq!(blob_attempts.load(Ordering::SeqCst), 1);
            assert!(format!("{err:#}").contains("Missing Content-Range"));
            server_task.abort();
        }

        // 2. Streamed mode fails fatally without retrying if resume returns 200 OK instead of 206.
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let blob_attempts = Arc::new(AtomicU64::new(0));
            let server_manifest_path = format!("/manifest/{}", built.manifest_hash);
            let server_blob_path = format!("/blob/{}", built.blob_id);
            let manifest_bytes = built.manifest_yarc.clone();
            let blob_bytes = built.blob_yarc.clone();
            let attempts = blob_attempts.clone();

            let server_task = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let manifest_path = server_manifest_path.clone();
                    let blob_path = server_blob_path.clone();
                    let manifest_bytes = manifest_bytes.clone();
                    let blob_bytes = blob_bytes.clone();
                    let attempts = attempts.clone();
                    tokio::spawn(async move {
                        let Some((path, _)) = read_http_request(&mut socket).await else {
                            return;
                        };
                        if path == manifest_path {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: \
                                 close\r\n\r\n",
                                manifest_bytes.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&manifest_bytes).await;
                        } else if path == blob_path {
                            let call = attempts.fetch_add(1, Ordering::SeqCst);
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: \
                                 close\r\n\r\n",
                                blob_bytes.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            if call == 0 {
                                let _ = socket.write_all(&blob_bytes[..blob_bytes.len() / 2]).await;
                            } else {
                                let _ = socket.write_all(&blob_bytes).await;
                            }
                        }
                    });
                }
            });

            let repo = NewRepo::new(base_url).with_tuning(fast_test_tuning(3));
            repo.update_index(std::slice::from_ref(&built.release), built.key).await;

            let downloads_root = tempfile::tempdir().unwrap();
            let dst_dir = downloads_root.path().join(&built.release.release_name);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

            let err = repo
                .download_app(
                    &built.release.release_name,
                    &dst_dir,
                    &reqwest::Client::new(),
                    DownloadMode::Streamed,
                    tx,
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();

            assert_eq!(blob_attempts.load(Ordering::SeqCst), 2);
            assert!(format!("{err:#}").contains("expected 206 Partial Content"));
            server_task.abort();
        }
    }
}
