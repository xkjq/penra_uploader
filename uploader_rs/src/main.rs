#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use eframe::{egui, NativeOptions};
use egui::CentralPanel;
use dicor_rs::{anonymize_file, anonymize_object, anonymize_object_with_profile, AnonymizeProfile};
mod upload;
mod assets;
mod install;
use upload::{upload_anon_dir, request_scan, SeriesInfo};
use dicom_viewer::{read_metadata, read_metadata_all};
use divue_rs::run_meta_viewer;
use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
use rayon::prelude::*;
use std::fs;
use rfd::FileDialog;
use interprocess::local_socket::{prelude::*, ConnectOptions, ListenerOptions, Name};
#[cfg(not(windows))]
use interprocess::local_socket::GenericFilePath;
#[cfg(windows)]
use interprocess::local_socket::GenericNamespaced;
use std::io::{Read, Write};
use fs2::FileExt;
use chrono::Utc;
use std::time::{Instant, Duration};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::reload;
use once_cell::sync::OnceCell;
use tracing_subscriber::prelude::*;

static FILTER_RELOADER: OnceCell<Box<dyn Fn(EnvFilter) -> Result<(), String> + Send + Sync>> = OnceCell::new();

fn runtime_ipc_dir() -> PathBuf {
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
        {
            return xdg;
        }
        return upload::uploader_config_dir();
    }
    #[cfg(windows)]
    {
        upload::uploader_config_dir()
    }
}

fn generate_random_seed() -> String {
    let mut entropy = [0u8; 16];
    #[cfg(unix)]
    {
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let _ = f.read_exact(&mut entropy);
        }
    }
    use std::time::{SystemTime, UNIX_EPOCH};
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let stack_addr = &entropy as *const _ as usize;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&entropy);
    hasher.update(&t.to_le_bytes());
    hasher.update(&pid.to_le_bytes());
    hasher.update(&stack_addr.to_le_bytes());
    let hash = hasher.finalize();
    hex::encode(&hash.as_bytes()[..16])
}

// Local-socket IPC helpers (interprocess 2.x requires converting the name first).
#[cfg(not(windows))]
fn local_socket_path(name: &str) -> PathBuf {
    runtime_ipc_dir().join(name)
}

fn local_socket_name(name: &str) -> std::io::Result<Name<'static>> {
    #[cfg(windows)]
    {
        name.to_ns_name::<GenericNamespaced>().map(|n| n.into_owned())
    }
    #[cfg(not(windows))]
    {
        local_socket_path(name)
            .to_string_lossy()
            .into_owned()
            .to_fs_name::<GenericFilePath>()
            .map(|n| n.into_owned())
    }
}

fn connect_ipc(name: &str) -> std::io::Result<LocalSocketStream> {
    local_socket_name(name)
        .and_then(|n| ConnectOptions::new().name(n).connect_sync())
}

fn bind_ipc(name: &str) -> std::io::Result<LocalSocketListener> {
    local_socket_name(name)
        .and_then(|n| ListenerOptions::new().name(n).create_sync())
}

#[cfg(test)]
mod ipc_tests {
    use super::*;

    #[test]
    fn local_socket_name_matches_platform_support() {
        let name = local_socket_name("uploader_rs_test").expect("ipc name should be valid");

        #[cfg(windows)]
        assert!(name.is_namespaced(), "windows IPC should use the local-socket namespace");

        #[cfg(not(windows))]
        assert!(name.is_path(), "unix IPC should use a filesystem socket path");
    }

    #[cfg(not(windows))]
    #[test]
    fn local_socket_path_is_absolute() {
        let path = local_socket_path("uploader_rs_test");
        assert!(path.is_absolute(), "unix IPC socket path should be absolute");
        assert_eq!(path.file_name().and_then(|v| v.to_str()), Some("uploader_rs_test"));
    }
}

const MAX_UI_MESSAGES_PER_FRAME: usize = 256;
const MAX_PROCESSED_MESSAGES: usize = 5_000;
const LOG_CACHE_REFRESH_INTERVAL: Duration = Duration::from_millis(800);

use once_cell::sync::Lazy;
use std::sync::mpsc as std_mpsc;

/// Which defacing backend the uploader requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DefaceBackendChoice {
    Geometric,
    Segmentation,
}

impl DefaceBackendChoice {
    fn label(self) -> &'static str {
        match self {
            DefaceBackendChoice::Geometric => "geometric",
            DefaceBackendChoice::Segmentation => "segmentation",
        }
    }
}

/// Defacing configuration carried from the UI/IPC to the processing worker.
///
/// The original (pre-deface) pixel hash is always retained for duplicate
/// detection regardless of these options.
#[derive(Clone, Debug)]
struct DefaceConfig {
    enabled: bool,
    backend: DefaceBackendChoice,
    /// Segmentation region: flat face cut or "deflesh" (external soft tissue).
    region: diface_rs::MaskRegion,
    /// Segmentation (face): also remove the orbital contents (eyes).
    include_orbits: bool,
    /// Segmentation (face): also remove the ears.
    include_ears: bool,
    /// Segmentation (face): also remove the zygoma and lateral skull base.
    include_zygoma: bool,
    /// Segmentation (face): strip the skull cap above the ears to the vertex.
    vertex_strip: bool,
    /// Segmentation safety band (mm) kept around the intracranial core.
    brain_protect_mm: f64,
    /// Deflesh: remove all external tissue (not just anterior of the brain
    /// centre), keeping only the intracranial contents and vault.
    deflesh_all: bool,
    /// Deflesh: feather width (mm) for the removal boundary (0 = hard cut).
    deflesh_smooth_mm: f64,
}

impl Default for DefaceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: DefaceBackendChoice::Segmentation,
            region: diface_rs::MaskRegion::Face,
            include_orbits: true,
            include_ears: true,
            // Opt-in: it removes the cheekbone and lateral skull base, which is
            // a bigger change than the face/ear defaults.
            include_zygoma: false,
            vertex_strip: true,
            brain_protect_mm: 2.0,
            // Anonymisation default: a hard cut (the feather deliberately keeps
            // part of the original signal at the boundary).
            deflesh_all: true,
            deflesh_smooth_mm: 0.0,
        }
    }
}

impl DefaceConfig {
    /// Build the `diface_rs` options for this configuration. Defacing always
    /// runs in place (names preserved) so the cached original hashes stay keyed
    /// by the same paths.
    fn to_options(&self) -> diface_rs::DefaceOptions {
        let backend = match self.backend {
            DefaceBackendChoice::Geometric => {
                diface_rs::BackendKind::Geometric(diface_rs::GeometricParams::default())
            }
            DefaceBackendChoice::Segmentation => {
                diface_rs::BackendKind::Segmentation(diface_rs::SegBackendParams {
                    region: self.region,
                    include_orbits: self.include_orbits,
                    include_ears: self.include_ears,
                    include_zygoma: self.include_zygoma,
                    vertex_strip: self.vertex_strip,
                    brain_protect_mm: self.brain_protect_mm,
                    deflesh_posterior_mm: if self.deflesh_all {
                        f64::INFINITY
                    } else {
                        0.0
                    },
                    deflesh_smooth_mm: self.deflesh_smooth_mm,
                    ..diface_rs::SegBackendParams::default()
                })
            }
        };
        diface_rs::DefaceOptions {
            backend,
            // Deface files in place; keep names and inputs.
            subdir_by_series: false,
            remove_original: false,
            // Need whole series to reconstruct a volume.
            min_slices: 3,
            ..diface_rs::DefaceOptions::default()
        }
    }
}

// Queue item sent to the processing worker. The `tx` is the UI sender so
// the worker can send progress/status messages back to the application.
struct QueueItem {
    dir: PathBuf,
    notify: bool,
    seed: Option<String>,
    /// How to blank facial voxels on the anonymised output.
    deface: DefaceConfig,
    tx: std_mpsc::Sender<String>,
}

/// Move files that could not be defaced out of the upload directory.
///
/// Defacing is fail-closed when enabled: an anonymised file whose pixels were
/// not actually defaced must never be uploaded. Files are moved to
/// `<root>/defacing_failed` (a sibling of `<root>/anon`), keeping them available
/// for inspection, and a `skipped.txt` manifest is written there.
///
/// Returns `(quarantine_dir, moved_count, errors)`. A file that cannot be moved
/// is deleted as a last resort (privacy over retaining an undefaced copy); if
/// even that fails, the error is returned so the UI can warn loudly.
fn quarantine_undefaced_files(anon_dir: &Path, files: &[PathBuf]) -> (PathBuf, usize, Vec<String>) {
    let root = anon_dir.parent().unwrap_or_else(|| Path::new("."));
    let quarantine = root.join("defacing_failed");
    let mut moved = 0usize;
    let mut errors = Vec::new();
    let mut manifest = String::new();
    for path in files {
        if !path.is_file() {
            continue;
        }
        let rel = path
            .strip_prefix(anon_dir)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| {
                PathBuf::from(path.file_name().unwrap_or_else(|| std::ffi::OsStr::new("file")))
            });
        let dest = quarantine.join(&rel);
        if let Some(parent) = dest.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                errors.push(format!("{}: {}", path.display(), e));
                continue;
            }
        }
        // Replacing an older quarantined copy is fine: this is the newest failure.
        let _ = fs::remove_file(&dest);
        let outcome = fs::rename(path, &dest).or_else(|_| {
            // Normally the same filesystem; copy + delete covers mount points.
            fs::copy(path, &dest).and_then(|_| fs::remove_file(path))
        });
        match outcome {
            Ok(()) => {
                manifest.push_str(&format!("{}\n", rel.display()));
                moved += 1;
            }
            Err(_) => {
                // Never leave an undefaced file where it can be uploaded.
                match fs::remove_file(path) {
                    Ok(()) => {
                        manifest.push_str(&format!("{} (deleted)\n", rel.display()));
                        moved += 1;
                    }
                    Err(e) => errors.push(format!("{}: {}", path.display(), e)),
                }
            }
        }
    }
    if !manifest.is_empty() {
        let _ = fs::write(quarantine.join("skipped.txt"), manifest);
    }
    (quarantine, moved, errors)
}

// Global processing queue + worker. Debounce is set to 2 seconds to coalesce
// multiple quick imports into a single processing window (user requested).
static PROCESS_QUEUE: Lazy<std_mpsc::Sender<QueueItem>> = Lazy::new(|| {
    let (s, r) = std_mpsc::channel::<QueueItem>();
    thread::spawn(move || {
        loop {
            // block until we have at least one item
            let first = match r.recv() {
                Ok(f) => f,
                Err(_) => break,
            };

            // collect additional items for the debounce window
            let mut items = vec![first];
            std::thread::sleep(Duration::from_secs(2));
            while let Ok(it) = r.try_recv() {
                items.push(it);
            }

            // Process each queued processing directory sequentially
            for qi in items.into_iter() {
                let processing_dir = qi.dir;
                let tx = qi.tx.clone();
                let notify_flag = qi.notify;
                let seed_clone = qi.seed.clone();
                let deface_cfg = qi.deface.clone();

                // compute anon_dir relative to the processing dir
                let anon_dir = processing_dir
                    .parent()
                    .and_then(|p| p.parent().map(|pp| pp.join("anon")))
                    .unwrap_or_else(|| PathBuf::from("anon"));

                // collect all files recursively from the processing dir and attempt
                // to anonymize them regardless of extension — the anonymizer will
                // return an error for non-DICOM files which are logged at debug level.
                let dcm_files: Vec<std::path::PathBuf> = upload::collect_files_recursive(&processing_dir)
                    .into_iter()
                    .filter(|p| p.is_file())
                    .collect();
                if dcm_files.is_empty() {
                    let _ = tx.send("No files found in export dir".to_string());
                }

                let total = dcm_files.len();
                if total > 0 {
                    let _ = tx.send("PROC:STEP:Anonymizing export files".to_string());
                    let processed_count = Arc::new(AtomicUsize::new(0));
                    let total_copy = total; // capture for closure
                    // (output path, original pixel hash) for every anonymised
                    // file. Needed to re-cache the hash after defacing changes
                    // the output pixels (duplicate detection must keep using the
                    // ORIGINAL pixels' hash).
                    let hash_records: Arc<std::sync::Mutex<Vec<(PathBuf, Option<String>)>>> =
                        Arc::new(std::sync::Mutex::new(Vec::with_capacity(total)));
                    // Share the platform profile across the batch so upload-time
                    // and site checks use the same allow-list. Offline installs
                    // fall back to the compiled profile.
                    let fetched_profile = upload::fetch_anonymize_profile();
                    if fetched_profile.is_none() {
                        let _ = tx.send(
                            "PROFILE:FALLBACK:Using the bundled de-identification profile"
                                .to_string(),
                        );
                    }
                    let default_profile = AnonymizeProfile::default();
                    let anon_profile = fetched_profile.as_ref().unwrap_or(&default_profile);
                    upload::set_active_profile(anon_profile);
                    // Unique retained values that are not on the site's value
                    // whitelist; the site will flag them until a reviewer
                    // approves them. Report a summary to the UI.
                    let unverified_seen: Arc<std::sync::Mutex<HashSet<String>>> =
                        Arc::new(std::sync::Mutex::new(HashSet::new()));
                    dcm_files.par_iter().for_each(|p| {
                        let tx = tx.clone();
                        let processed_count = processed_count.clone();
                        let seed = seed_clone.clone();
                        let hash_records = hash_records.clone();
                        let unverified_seen = unverified_seen.clone();
                        let report_unverified = |obj: &dicom_object::DefaultDicomObject| {
                            let unverified =
                                upload::reviewable_unverified_values(obj, anon_profile);
                            if unverified.is_empty() {
                                return;
                            }
                            if let Ok(mut seen) = unverified_seen.lock() {
                                for item in unverified {
                                    let key = format!("{}|{}", item.tag, item.value);
                                    if seen.insert(key.clone()) {
                                        let _ = tx.send(format!(
                                            "PROFILE:UNVERIFIED:{}",
                                            key
                                        ));
                                    }
                                }
                            }
                        };
                        // Open each input once, hash its pixels, then anonymize the
                        // same in-memory object. Compression is lossless, so the
                        // input digest equals the output's, and the anonymized
                        // object lets us register ready-file metadata without
                        // re-opening the output.
                        let obj = match dicom_object::open_file(p) {
                            Ok(o) => o,
                            Err(e) => {
                                upload::log_rpc_debug(&format!("Anon skipped {}: {}", p.display(), e));
                                let done = processed_count.fetch_add(1, Ordering::SeqCst) + 1;
                                let report_interval = std::cmp::max(1, total_copy / 50);
                                if (done % report_interval == 0) || (done == total_copy) {
                                    let _ = tx.send(format!("PROC:PROG:{}", done as f32 / (total_copy as f32)));
                                }
                                return;
                            }
                        };
                        let pixel_hash = upload::calculate_pixel_hash_from_obj(&obj);
                        let handle_ok = |out: &std::path::Path,
                                             anon_obj: &dicom_object::DefaultDicomObject,
                                             tx: &std_mpsc::Sender<String>| {
                            if let Ok(mut g) = hash_records.lock() {
                                g.push((out.to_path_buf(), pixel_hash.clone()));
                            }
                            upload::cache_ready_file_from_obj(out, anon_obj, pixel_hash.clone(), anon_profile);
                            match &pixel_hash {
                                Some(hash_hex) => {
                                    let _ = tx.send(format!("Hash {}: {}", out.display(), hash_hex));
                                }
                                None => {
                                    let _ = tx.send(format!("Hash {}: <no PixelData>", out.display()));
                                }
                            }
                        };
                        match anonymize_object_with_profile(obj, p, &anon_dir, true, false, false, seed.as_deref(), anon_profile) {
                            Ok((out, anon_obj)) => {
                                let _ = tx.send(format!("Anonymized: {}", out.display()));
                                report_unverified(&anon_obj);
                                handle_ok(&out, &anon_obj, &tx);
                            }
                            Err(e) => {
                                if is_burned_in_annotation_error(&e) {
                                    // Retry: the object was consumed, so re-open.
                                    match dicom_object::open_file(p)
                                        .map_err(|e2| format!("reopen failed: {}", e2))
                                        .and_then(|obj2| anonymize_object_with_profile(obj2, p, &anon_dir, true, false, true, seed.as_deref(), anon_profile))
                                    {
                                        Ok((out, anon_obj)) => {
                                            let _ = tx.send(format!("Anonymized with burned-in flag: {}", out.display()));
                                            let _ = tx.send("Detected Burned In Annotation=YES. This series will require confirmation before upload.".to_string());
                                            report_unverified(&anon_obj);
                                            handle_ok(&out, &anon_obj, &tx);
                                        }
                                        Err(e2) => {
                                            upload::log_rpc_debug(&format!(
                                                "Anon skipped {} after burned-in retry: {}",
                                                p.display(),
                                                e2
                                            ));
                                        }
                                    }
                                } else {
                                    // Log non-DICOM / unrecognised files quietly; don't flood the UI.
                                    upload::log_rpc_debug(&format!("Anon skipped {}: {}", p.display(), e));
                                }
                            }
                        }
                        let done = processed_count.fetch_add(1, Ordering::SeqCst) + 1;
                        let report_interval = std::cmp::max(1, total_copy / 50);
                        if (done % report_interval == 0) || (done == total_copy) {
                            let prog = done as f32 / (total_copy as f32);
                            let _ = tx.send(format!("PROC:PROG:{}", prog));
                        }
                    });

                    if let Ok(seen) = unverified_seen.lock() {
                        if !seen.is_empty() {
                            let _ = tx.send(format!(
                                "PROFILE:UNVERIFIED_COUNT:{}",
                                seen.len()
                            ));
                        }
                    }

                    // ── Defacing pass ─────────────────────────────────────
                    // Runs after anonymisation because it needs whole series
                    // reconstructed in 3D. The defaced output overwrites the
                    // anonymised files in place; we then re-cache each output
                    // with the ORIGINAL pixel hash so duplicate detection is
                    // unaffected by the (intentionally) changed pixels.
                    //
                    // Fail closed: any file the defacer could not process (scout,
                    // multi-frame, secondary capture, SEG/RTSTRUCT, the
                    // non-largest orientation group, or a series below
                    // `min_slices`) is moved out of the anon directory to
                    // `<root>/defacing_failed` and therefore never uploaded.
                    if deface_cfg.enabled {
                        let _ = tx.send("PROC:STEP:Defacing facial voxels".to_string());
                        let records = hash_records.lock().map(|g| g.clone()).unwrap_or_default();
                        let deface_opts = deface_cfg.to_options();
                        let skipped: Vec<PathBuf> =
                            match diface_rs::deface_dir_in_place(&anon_dir, &deface_opts) {
                                Ok(report) => {
                                    let removed: usize =
                                        report.series.iter().map(|s| s.removed_voxels).sum();
                                    let series_n = report.series.len();
                                    for w in &report.warnings {
                                        let _ = tx.send(format!("Deface warning: {w}"));
                                    }
                                    let _ = tx.send(format!(
                                        "Defaced {series_n} series with the {} backend ({removed} voxels blanked); duplicate hashes kept from original pixels",
                                        deface_cfg.backend.label()
                                    ));
                                    report.skipped_files
                                }
                                Err(e) => {
                                    let _ = tx.send(format!("Defacing failed: {e}"));
                                    // Fail closed: if the pass could not complete,
                                    // no file in the anonymised directory can be
                                    // trusted.
                                    upload::collect_files_recursive(&anon_dir)
                                        .into_iter()
                                        .filter(|p| p.is_file())
                                        .collect()
                                }
                            };

                        if !skipped.is_empty() {
                            let mut skipped = skipped;
                            skipped.sort();
                            skipped.dedup();
                            for p in &skipped {
                                upload::log_rpc_warn(&format!(
                                    "Defacing skipped {}; excluded from upload",
                                    p.display()
                                ));
                            }
                            let (quarantine, moved, errors) =
                                quarantine_undefaced_files(&anon_dir, &skipped);
                            if moved > 0 {
                                let _ = tx.send(format!(
                                    "Defacing skipped {moved} file(s); moved to {} and excluded from upload",
                                    quarantine.display()
                                ));
                            }
                            for e in errors {
                                let _ = tx.send(format!("Defacing quarantine error: {e}"));
                            }
                        }
                        // Defacing rewrites pixels uncompressed; recompress
                        // each output that is still present (quarantined files
                        // were moved out above).
                        let _ = tx.send("PROC:STEP:Compressing defaced files".to_string());
                        let outputs: Vec<PathBuf> = records
                            .iter()
                            .map(|(p, _)| p.clone())
                            .filter(|p| p.exists())
                            .collect();
                        outputs.par_iter().for_each(|path| {
                            match dicom_object::open_file(path) {
                                Ok(mut obj) => {
                                    match dicor_rs::compress_to_jpegls(&mut obj) {
                                        Ok(true) | Ok(false) => {
                                            if let Err(e) = obj.write_to_file(path) {
                                                upload::log_rpc_debug(&format!(
                                                    "recompress write failed for {}: {}",
                                                    path.display(),
                                                    e
                                                ));
                                            }
                                        }
                                        Err(e) => upload::log_rpc_debug(&format!(
                                            "recompress failed for {}: {}",
                                            path.display(),
                                            e
                                        )),
                                    }
                                }
                                Err(e) => upload::log_rpc_debug(&format!(
                                    "recompress open failed for {}: {}",
                                    path.display(),
                                    e
                                )),
                            }
                        });

                        // Re-cache each output's ORIGINAL pixel hash against the
                        // defaced+recompressed file's new size/mtime. A subsequent
                        // scan then keeps the original hash (duplicate detection is
                        // unaffected by defacing or recompression: JPEG-LS is
                        // lossless).
                        for (path, hash) in records.iter() {
                            if let Some(h) = hash {
                                if path.exists() {
                                    upload::cache_pixel_hash(path, h);
                                }
                            }
                        }
                        // Rebuild ready metadata from the defaced files only.
                        let _ = upload::request_scan(&anon_dir, Some(tx.clone()));
                    }
                }

                if notify_flag {
                    // notify any running instance via local socket
                    let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| format!("pid{}", std::process::id()));
                    let ipc_name = format!("uploader_rs_{}", user);
                    if let Ok(mut s) = connect_ipc(ipc_name.as_str()) {
                        if s.write_all(b"loaded").is_ok() {
                            let _ = tx.send("Sent IPC 'loaded'".to_string());
                        } else {
                            let _ = tx.send("Failed to write to IPC socket".to_string());
                        }
                    } else {
                        let _ = tx.send("Failed to connect to IPC socket".to_string());
                    }
                }

                // attempt to clean up the processing directory we created (best-effort)
                if processing_dir.exists() {
                    if let Err(e) = fs::remove_dir_all(&processing_dir) {
                        let _ = tx.send(format!("Failed to remove processing dir {}: {}", processing_dir.display(), e));
                    } else {
                        let _ = tx.send(format!("Cleaned processing dir {}", processing_dir.display()));
                    }
                }

                // also prune any empty directories left under the export root (best-effort)
                if let Some(processing_parent) = processing_dir.parent() {
                    if let Some(export_root_parent) = processing_parent.parent() {
                        let export_root = export_root_parent.join("export");
                        if export_root.exists() {
                            fn prune_empty_dirs(dir: &std::path::Path) {
                                if let Ok(entries) = fs::read_dir(dir) {
                                    for e in entries.flatten() {
                                        let p = e.path();
                                        if p.is_dir() {
                                            prune_empty_dirs(&p);
                                        }
                                    }
                                }
                                if let Ok(mut it) = fs::read_dir(dir) {
                                    if it.next().is_none() {
                                        let _ = fs::remove_dir(dir);
                                    }
                                }
                            }
                            if let Ok(entries) = fs::read_dir(&export_root) {
                                for e in entries.flatten() {
                                    let p = e.path();
                                    if p.is_dir() {
                                        prune_empty_dirs(&p);
                                    }
                                }
                            }
                        }
                    }
                }

                // Refresh duplicate flags using cached hashes and push latest ready list.
                if let Err(e) = request_scan(&anon_dir, Some(tx.clone())) {
                    let _ = tx.send(format!("Ready-list refresh failed: {}", e));
                }
            }
        }
    });
    s
});

fn enqueue_export_processing(
    export: PathBuf,
    tx: std_mpsc::Sender<String>,
    notify_flag: bool,
    seed_clone: Option<String>,
    deface: DefaceConfig,
) {
    thread::spawn(move || {
        let anon_dir = export
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
            .join("anon");

        // ensure export and anon directories exist (create if missing)
        if let Err(e) = fs::create_dir_all(&export) {
            let _ = tx.send(format!("Failed to create export dir {}: {}", export.display(), e));
        }
        if let Err(e) = fs::create_dir_all(&anon_dir) {
            let _ = tx.send(format!("Failed to create anon dir {}: {}", anon_dir.display(), e));
        }

        // Move current export contents into a timestamped processing directory
        // so exporter cleanup does not race anonymization.
        let processing_parent = export
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
            .join("processing");
        let processing_dir = processing_parent.join(format!("run-{}", Utc::now().timestamp_millis()));
        if let Err(e) = fs::create_dir_all(&processing_dir) {
            let _ = tx.send(format!("Failed to create processing dir {}: {}", processing_dir.display(), e));
        } else if let Ok(entries) = fs::read_dir(&export) {
            for e in entries.flatten() {
                let p = e.path();
                if let Some(fname) = p.file_name() {
                    let dest = processing_dir.join(fname);
                    match fs::rename(&p, &dest) {
                        Ok(_) => {
                            let _ = tx.send(format!("Moved {} -> {}", p.display(), dest.display()));
                        }
                        Err(_) => match fs::copy(&p, &dest) {
                            Ok(_) => {
                                let _ = fs::remove_file(&p);
                                let _ = tx.send(format!("Copied+removed {} -> {}", p.display(), dest.display()));
                            }
                            Err(e) => {
                                let _ = tx.send(format!("Failed to move {}: {}", p.display(), e));
                            }
                        },
                    }
                }
            }
        }

        let qi = QueueItem {
            dir: processing_dir.clone(),
            notify: notify_flag,
            seed: seed_clone,
            deface,
            tx: tx.clone(),
        };
        if let Err(e) = PROCESS_QUEUE.send(qi) {
            let _ = tx.send(format!("Failed to enqueue processing dir: {}", e));
        } else {
            let _ = tx.send(format!("Enqueued processing run: {}", processing_dir.display()));
        }

        let _ = tx.send("done".to_string());
    });
}

/// Returns true if the export directory contains any files (recursively).
/// Used at startup to decide whether there is outstanding work to anonymize
/// before running an immediate scan.
fn export_has_files(export: &std::path::Path) -> bool {
    let mut stack: Vec<PathBuf> = vec![export.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_file() {
                    return true;
                } else if p.is_dir() {
                    stack.push(p);
                }
            }
        }
    }
    false
}

fn human_size(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.1} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{} B", bytes)
    }
}

fn is_duplicate_refresh_step(step: &str) -> bool {
    step.trim() == "Refreshing duplicate status"
}

fn is_burned_in_annotation_error(err: &str) -> bool {
    err.to_ascii_lowercase().contains("burned in annotation")
}

/// Detect a remote/Citrix session where hardware wgpu adapters are often
/// virtualized or lost. The env vars are the ones exposed by Windows RDP and
/// Citrix ICA sessions; a Citrix deployment that omits them can still use
/// `UPLOADER_RENDERER=glow`.
fn remote_session_detected() -> bool {
    let session = std::env::var("SESSIONNAME").unwrap_or_default().to_ascii_lowercase();
    if session.contains("rdp") || session.contains("ica") {
        return true;
    }
    for key in ["ICA_CLIENT_NAME", "CITRIX_SESSION", "CITRIX_WORKSPACE_APP"] {
        if std::env::var_os(key).is_some() {
            return true;
        }
    }
    if let Ok(client) = std::env::var("CLIENTNAME") {
        let client = client.trim();
        if !client.is_empty() && !client.eq_ignore_ascii_case("console") {
            return true;
        }
    }
    false
}

/// Pick the eframe renderer. `UPLOADER_RENDERER=glow|wgpu` overrides the
/// automatic choice; otherwise remote/Citrix sessions default to Glow because
/// wgpu device loss on virtualized adapters prevents the window from rendering.
fn select_renderer() -> eframe::Renderer {
    if let Ok(value) = std::env::var("UPLOADER_RENDERER") {
        match value.trim().to_ascii_lowercase().as_str() {
            "glow" | "opengl" | "gl" => {
                tracing::info!("Using Glow renderer (UPLOADER_RENDERER={})", value);
                return eframe::Renderer::Glow;
            }
            "wgpu" => {
                tracing::info!("Using wgpu renderer (UPLOADER_RENDERER={})", value);
                return eframe::Renderer::Wgpu;
            }
            other => tracing::warn!(
                "Unknown UPLOADER_RENDERER '{}'; expected 'glow' or 'wgpu'",
                other
            ),
        }
    }
    if remote_session_detected() {
        tracing::info!("Remote/Citrix session detected; using the Glow renderer");
        eframe::Renderer::Glow
    } else {
        tracing::info!("Using the wgpu renderer");
        eframe::Renderer::Wgpu
    }
}

fn duplicate_status_color() -> egui::Color32 {
    egui::Color32::from_rgb(196, 172, 96)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StudySortMode {
    LoadedOrder,
    StudyDate,
    PatientName,
    Examination,
    StudyUid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortDirection {
    Asc,
    Desc,
}

impl SortDirection {
    fn label(self) -> &'static str {
        match self {
            SortDirection::Asc => "Asc",
            SortDirection::Desc => "Desc",
        }
    }

    fn apply(self, ordering: std::cmp::Ordering) -> std::cmp::Ordering {
        match self {
            SortDirection::Asc => ordering,
            SortDirection::Desc => ordering.reverse(),
        }
    }
}

impl StudySortMode {
    fn label(self) -> &'static str {
        match self {
            StudySortMode::LoadedOrder => "Loaded order",
            StudySortMode::StudyDate => "Study date",
            StudySortMode::PatientName => "Patient name",
            StudySortMode::Examination => "Examination",
            StudySortMode::StudyUid => "Study UID",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SeriesSortMode {
    LoadedOrder,
    SeriesNumber,
    Modality,
    Description,
    FileName,
}

impl SeriesSortMode {
    fn label(self) -> &'static str {
        match self {
            SeriesSortMode::LoadedOrder => "Loaded order",
            SeriesSortMode::SeriesNumber => "Series number",
            SeriesSortMode::Modality => "Modality",
            SeriesSortMode::Description => "Description",
            SeriesSortMode::FileName => "File name",
        }
    }
}

fn cmp_optional_text(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    match (
        a.map(|s| s.trim()).filter(|s| !s.is_empty()),
        b.map(|s| s.trim()).filter(|s| !s.is_empty()),
    ) {
        (Some(a), Some(b)) => a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()).then_with(|| a.cmp(b)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn cmp_optional_number_text(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    let parse = |value: Option<&str>| {
        value
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<i64>().ok())
    };
    match (parse(a), parse(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => cmp_optional_text(a, b),
    }
}

fn compare_study_series(a: &SeriesInfo, b: &SeriesInfo, mode: StudySortMode) -> std::cmp::Ordering {
    match mode {
        StudySortMode::LoadedOrder => a.loaded_order.cmp(&b.loaded_order).then_with(|| a.series_uid.cmp(&b.series_uid)),
        StudySortMode::StudyDate => cmp_optional_text(a.study_date.as_deref(), b.study_date.as_deref()).then_with(|| a.loaded_order.cmp(&b.loaded_order)),
        StudySortMode::PatientName => cmp_optional_text(a.patient_name.as_deref(), b.patient_name.as_deref()).then_with(|| a.loaded_order.cmp(&b.loaded_order)),
        StudySortMode::Examination => cmp_optional_text(a.examination.as_deref(), b.examination.as_deref()).then_with(|| a.loaded_order.cmp(&b.loaded_order)),
        StudySortMode::StudyUid => cmp_optional_text(a.study_uid.as_deref(), b.study_uid.as_deref()).then_with(|| a.loaded_order.cmp(&b.loaded_order)),
    }
}

fn compare_study_series_with_direction(
    a: &SeriesInfo,
    b: &SeriesInfo,
    mode: StudySortMode,
    direction: SortDirection,
) -> std::cmp::Ordering {
    direction.apply(compare_study_series(a, b, mode))
}

fn compare_series_entries(
    a: &SeriesInfo,
    b: &SeriesInfo,
    mode: SeriesSortMode,
    direction: SortDirection,
) -> std::cmp::Ordering {
    let ordering = match mode {
        SeriesSortMode::LoadedOrder => a.loaded_order.cmp(&b.loaded_order).then_with(|| a.series_uid.cmp(&b.series_uid)),
        SeriesSortMode::SeriesNumber => cmp_optional_number_text(a.series_number.as_deref(), b.series_number.as_deref()).then_with(|| a.loaded_order.cmp(&b.loaded_order)),
        SeriesSortMode::Modality => cmp_optional_text(a.modality.as_deref(), b.modality.as_deref()).then_with(|| a.loaded_order.cmp(&b.loaded_order)),
        SeriesSortMode::Description => cmp_optional_text(a.series_description.as_deref(), b.series_description.as_deref()).then_with(|| a.loaded_order.cmp(&b.loaded_order)),
        SeriesSortMode::FileName => {
            let a_name = a.files.first().and_then(|f| f.path.file_name()).and_then(|s| s.to_str());
            let b_name = b.files.first().and_then(|f| f.path.file_name()).and_then(|s| s.to_str());
            cmp_optional_text(a_name, b_name).then_with(|| a.loaded_order.cmp(&b.loaded_order))
        }
    };
    direction.apply(ordering)
}

struct AppState {
    last_msg: String,
    export_dir: PathBuf,
    rx: Option<Receiver<String>>,
    // processing progress/state shown in UI
    processing_step: Option<String>,
    processing_progress: f32,
    // shared sender for background tasks -> GUI
    tx: Option<mpsc::Sender<String>>,
    processed: Vec<String>,
    seed: Option<String>,
    shared_seed: Option<Arc<std::sync::Mutex<Option<String>>>>,
    shared_deface: Option<Arc<std::sync::Mutex<DefaceConfig>>>,
    username: String,
    password: String,
    logged_in_user: Option<String>,
    move_files: bool,
    recurse_depth: i32,
    ext_filter: String,
    notify_on_process: bool,
    /// Defacing configuration for the anonymised output. The original
    /// (pre-deface) pixel hash is retained for duplicate detection.
    deface_cfg: DefaceConfig,
    login_open: bool,
    ready_series: Vec<SeriesInfo>,
    selected_series: Vec<bool>,
    // theme: true = dark, false = light
    theme_dark: bool,
    base_url_mode: i32,
    custom_base_url: String,
    skip_ssl: bool,
    // number of parallel threads used for file operations/anonymization
    anon_threads: usize,
    request_timeout_secs: u64,
    // metadata viewer state
    metadata_window_open: bool,
    metadata_compare_open: bool,
    metadata_single: Option<(String, HashMap<String,String>)>,
    metadata_compare: Vec<(String, HashMap<String,String>)>,
    selected_files_for_meta: HashSet<String>,
    metadata_select_mode: bool,
    log_window_open: bool,
    about_open: bool,
    // cached logo texture for About window
    logo_tex: Option<egui::TextureHandle>,
    // import dialog state
    import_dialog_open: bool,
    import_src: Option<PathBuf>,
    log_level: String,
    confirm_remove_all: bool,
    // when set, the app should exit (message explains why)
    exit_requested: Option<String>,
    // time to exit after showing toast (if any)
    exit_at: Option<Instant>,
    // in-app toast messages (message, expire_at)
    toasts: Vec<(String, Instant)>,
    // expanded request/response logs cached for UI windows
    log_cache: String,
    log_cache_last_refresh: Option<Instant>,
    // split-series UI state: which series index has the panel open, and the tag keyword
    split_series_open: Option<usize>,
    split_tag_input: String,
    study_sort_mode: StudySortMode,
    study_sort_direction: SortDirection,
    series_sort_mode: SeriesSortMode,
    series_sort_direction: SortDirection,
    uploaded_series: HashSet<String>,
    uploaded_studies: HashSet<String>,
    duplicate_refresh_in_progress: bool,
    burned_in_series_confirmed: HashSet<String>,
    descriptive_series_confirmed: HashSet<String>,
    /// None = individual states; Some(true) = all expanded; Some(false) = all collapsed
    studies_collapsed: Option<bool>,
}

fn descriptive_tag_label(tag: &str) -> &str {
    match tag {
        "(0008,1030)" => "StudyDescription",
        "(0008,103E)" => "SeriesDescription",
        "(0018,1030)" => "ProtocolName",
        _ => tag,
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            last_msg: String::new(),
            export_dir: {
                if cfg!(target_os = "windows") {
                    let base = PathBuf::from(r"C:\uploader");
                    let export = base.join("export");
                    let anon = base.join("anon");
                    let _ = std::fs::create_dir_all(&export);
                    let _ = std::fs::create_dir_all(&anon);
                    export
                } else {
                    let export = std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join("export");
                    let anon = export.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from(".")).join("anon");
                    let _ = std::fs::create_dir_all(&export);
                    let _ = std::fs::create_dir_all(&anon);
                    export
                }
            },
            rx: None,
            processing_step: None,
            processing_progress: 0.0,
            tx: None,
            processed: Vec::new(),
            seed: {
                // Generate a unique session seed so all studies anonymized within this
                // session share the same seed, keeping patient pseudonyms and date shifts
                // consistent across the session without requiring user input.
                Some(generate_random_seed())
            },
            shared_seed: None,
            shared_deface: None,
            username: String::new(),
            password: String::new(),
            logged_in_user: None,
            move_files: false,
            recurse_depth: -1,
            ext_filter: "".to_string(),
            notify_on_process: false,
            deface_cfg: DefaceConfig::default(),
            ready_series: Vec::new(),
            selected_series: Vec::new(),
            base_url_mode: {
                // decide initial mode from saved config
                let cfg = upload::load_base_url();
                if let Some(s) = cfg {
                    if s == "https://www.penracourses.org.uk" { 0 } else if s == "http://localhost:8080" { 1 } else { 2 }
                } else {
                    0
                }
            },
            theme_dark: {
                match upload::load_theme() {
                    Some(t) => t == "dark",
                    None => true,
                }
            },
            custom_base_url: upload::load_base_url().unwrap_or_default(),
            skip_ssl: upload::load_skip_ssl(),
            anon_threads: upload::load_parallelism().unwrap_or_else(|| {
                let n = num_cpus::get(); if n > 1 { n.saturating_sub(1) } else { 1 }
            }),
            request_timeout_secs: upload::load_request_timeout_secs(),
            metadata_window_open: false,
            metadata_compare_open: false,
            metadata_single: None,
            metadata_compare: Vec::new(),
            selected_files_for_meta: HashSet::new(),
            metadata_select_mode: false,
            log_window_open: false,
            about_open: false,
            import_dialog_open: false,
            import_src: None,
            // Cheap local check only; the actual (network) token validation is
            // deferred to a background thread after the window is created so a
            // slow server cannot block application startup.
            login_open: !upload::has_api_token(),
            confirm_remove_all: false,
            exit_requested: None,
            exit_at: None,
            toasts: Vec::new(),
            log_cache: String::new(),
            log_cache_last_refresh: None,
            split_series_open: None,
            split_tag_input: String::new(),
            studies_collapsed: None,
            study_sort_mode: StudySortMode::LoadedOrder,
            study_sort_direction: SortDirection::Asc,
            series_sort_mode: SeriesSortMode::LoadedOrder,
            series_sort_direction: SortDirection::Asc,
            uploaded_series: HashSet::new(),
            uploaded_studies: HashSet::new(),
            duplicate_refresh_in_progress: false,
            burned_in_series_confirmed: HashSet::new(),
            descriptive_series_confirmed: HashSet::new(),
            log_level: std::env::var("RUST_LOG").ok().or_else(|| upload::load_log_level()).unwrap_or_else(|| "info".to_string()),
            logo_tex: None,
        }
    }
}

impl AppState {
    fn update_seed(&mut self, new_seed: Option<String>) {
        self.seed = new_seed.clone();
        if let Some(ref shared) = self.shared_seed {
            if let Ok(mut lock) = shared.lock() {
                *lock = new_seed;
            }
        }
    }

    fn generate_new_seed(&mut self) {
        let new_seed = Some(generate_random_seed());
        self.update_seed(new_seed);
        self.last_msg = "Started new patient (generated new anonymization seed)".to_string();
        self.add_toast("Started new patient (anonymization seed updated)".to_string(), 4000);
    }

    fn mark_duplicate_check_pending(&mut self) {
        for series in &mut self.ready_series {
            for f in &mut series.files {
                if !f.hash.is_empty() {
                    f.duplicate_checked = false;
                }
            }
            series.duplicate_checked_files = series.files.iter().filter(|f| f.duplicate_checked).count();
        }
    }

    fn sync_burned_in_confirmations(&mut self) {
        let flagged: HashSet<String> = self
            .ready_series
            .iter()
            .filter(|s| s.burned_in_annotation_detected)
            .map(|s| s.series_uid.clone())
            .collect();
        self.burned_in_series_confirmed
            .retain(|series_uid| flagged.contains(series_uid));
    }

    fn sync_descriptive_confirmations(&mut self) {
        let flagged: HashSet<String> = self
            .ready_series
            .iter()
            .filter(|s| s.descriptive_review_required)
            .map(|s| s.series_uid.clone())
            .collect();
        self.descriptive_series_confirmed
            .retain(|series_uid| flagged.contains(series_uid));
    }

    /// Submit locally approved descriptive values to the site allow-list.
    ///
    /// Runs on a worker so the UI stays responsive; the result comes back as an
    /// `ALLOW:RESULT:` message and clears the matching series flags.
    fn submit_value_approvals(
        &mut self,
        marker: String,
        values: Vec<upload::UnverifiedValue>,
    ) {
        if values.is_empty() {
            return;
        }
        let Some(tx) = self.tx.clone() else {
            self.last_msg = "Could not submit approvals: not connected".to_string();
            self.add_toast(self.last_msg.clone(), 5000);
            return;
        };
        std::thread::spawn(move || match upload::submit_allowed_values(&values) {
            Ok(response) => {
                upload::remember_allowed_values(&values);
                let _ = tx.send(format!(
                    "ALLOW:RESULT:{}|{}|{}|{}",
                    marker,
                    response.created,
                    response.existing,
                    response.rejected.len()
                ));
            }
            Err(error) => {
                let _ = tx.send(format!("ALLOW:RESULT:ERR:{}", error));
            }
        });
    }

    fn unconfirmed_burned_in_series(&self) -> Vec<String> {
        let mut blocked: Vec<String> = Vec::new();
        for series in &self.ready_series {
            if series.burned_in_annotation_detected
                && !self.burned_in_series_confirmed.contains(&series.series_uid)
            {
                let label = series
                    .series_description
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| series.series_uid.clone());
                blocked.push(label);
            }
        }
        blocked
    }

    fn unconfirmed_descriptive_series(&self) -> Vec<String> {
        let mut blocked: Vec<String> = Vec::new();
        for series in &self.ready_series {
            if series.descriptive_review_required
                && !self.descriptive_series_confirmed.contains(&series.series_uid)
            {
                let label = series
                    .series_description
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| series.series_uid.clone());
                blocked.push(label);
            }
        }
        blocked
    }

    fn add_toast(&mut self, msg: String, duration_ms: u64) {
        let expire = Instant::now() + Duration::from_millis(duration_ms);
        self.toasts.push((msg, expire));
    }

    fn trim_processed_messages(&mut self) {
        if self.processed.len() > MAX_PROCESSED_MESSAGES {
            let overflow = self.processed.len() - MAX_PROCESSED_MESSAGES;
            self.processed.drain(0..overflow);
        }
    }

    /// Launch diviz-rs with the given file paths. Tries PATH first, then workspace fallback.
    fn launch_diviz(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            self.last_msg = "No files to view".to_string();
            return;
        }
        let try_spawn = |cmd: &str, args: &[String]| -> Result<std::process::Child, std::io::Error> {
            Command::new(cmd).args(args).spawn()
        };
        match try_spawn("diviz-rs", &paths) {
            Ok(_) => { self.last_msg = "Launched diviz-rs".to_string(); }
            Err(_) => {
                let mut candidates: Vec<std::path::PathBuf> = Vec::new();
                let mut push_targets = |root: &std::path::Path| {
                    candidates.push(root.join("diviz-rs/target/debug/diviz-rs"));
                    candidates.push(root.join("diviz-rs/target/release/diviz-rs"));
                };
                if let Ok(cwd) = std::env::current_dir() {
                    let mut cur = Some(cwd.as_path());
                    for _ in 0..6 {
                        if let Some(p) = cur { push_targets(p); cur = p.parent(); } else { break; }
                    }
                }
                if let Ok(exe) = std::env::current_exe() {
                    let mut cur = exe.parent();
                    for _ in 0..8 {
                        if let Some(p) = cur { push_targets(p); cur = p.parent(); } else { break; }
                    }
                }
                if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
                    let mut cur = std::path::Path::new(&manifest_dir).parent();
                    for _ in 0..6 {
                        if let Some(p) = cur { push_targets(p); cur = p.parent(); } else { break; }
                    }
                }
                let mut launched = false;
                let mut seen = std::collections::HashSet::new();
                for cand in candidates {
                    let key = cand.to_string_lossy().to_string();
                    if !seen.insert(key.clone()) { continue; }
                    if cand.exists() {
                        if try_spawn(cand.to_str().unwrap_or(""), &paths).is_ok() {
                            launched = true;
                            break;
                        }
                    }
                }
                self.last_msg = if launched {
                    "Launched diviz-rs (fallback)".to_string()
                } else {
                    "Failed to launch diviz-rs; ensure it is built or in PATH".to_string()
                };
            }
        }
    }

    fn refresh_log_cache(&mut self, force: bool) {
        let now = Instant::now();
        if !force {
            if let Some(last) = self.log_cache_last_refresh {
                if now.saturating_duration_since(last) < LOG_CACHE_REFRESH_INTERVAL {
                    return;
                }
            }
        }

        let p = upload::log_file_path();
        let contents = std::fs::read_to_string(&p).unwrap_or_else(|_| "(no logs)".to_string());

        self.log_cache = contents;
        self.log_cache_last_refresh = Some(now);
    }

    fn spawn_login(&mut self, user: String, pass: String) {
        let tx = match &self.tx {
            Some(t) => t.clone(),
            None => {
                // fall back to a local channel if tx not available
                let (t, _r) = mpsc::channel::<String>();
                t
            }
        };
        thread::spawn(move || {
            let base = upload::base_site_url();
            let url = format!("{}{}", base, "/api/atlas/create_api_token");
            let token_check = format!("{}{}", base, "/api/atlas/token_check");
            let client = match upload::make_client(None) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(format!("Login client build failed: {}", e));
                    let _ = tx.send("done".to_string());
                    return;
                }
            };
            let body = serde_json::json!({"username": user, "password": pass});
            match client.post(&url).json(&body).send() {
                Ok(r) => {
                    if r.status().is_success() {
                        if let Ok(v) = r.json::<serde_json::Value>() {
                            if let Some(t) = v.get("token").and_then(|x| x.as_str()) {
                                if upload::save_api_token(t) {
                                    let _ = tx.send("Login successful".to_string());
                                    // validate token and fetch username
                                    let vc_res = client
                                        .post(&token_check)
                                        .header("Authorization", format!("Bearer {}", t))
                                        .send();
                                    match vc_res {
                                        Ok(vc) => {
                                            if vc.status().is_success() {
                                                if let Ok(info) = vc.json::<serde_json::Value>() {
                                                    if info.get("valid").and_then(|b| b.as_bool()).unwrap_or(false) {
                                                        let uname = info.get("username").and_then(|s| s.as_str()).unwrap_or("API token");
                                                        let _ = tx.send(format!("LOGIN_USER:{}", uname));
                                                    } else {
                                                        let _ = tx.send("Token invalid after login".to_string());
                                                    }
                                                }
                                            } else {
                                                let _ = tx.send(format!("Token check failed: HTTP {}", vc.status()));
                                            }
                                        }
                                        Err(e) => { let _ = tx.send(format!("Token check request error: {}", e)); }
                                    }
                                } else {
                                    let _ = tx.send("Login received token but failed to save".to_string());
                                }
                            } else {
                                let _ = tx.send("Login response missing token".to_string());
                            }
                        } else {
                            let _ = tx.send("Failed to parse login response".to_string());
                        }
                    } else {
                        let _ = tx.send(format!("Login failed: HTTP {}", r.status()));
                    }
                }
                Err(e) => { let _ = tx.send(format!("Login request error: {}", e)); }
            }
            let _ = tx.send("done".to_string());
        });
    }
    fn anon_dir(&self) -> PathBuf {
        self.export_dir.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from(".")).join("anon")
    }

    // Spawn the anonymize+notify processing for the export directory.
    // Reused by the UI button and by IPC 'loaded' notifications.
    fn trigger_process_export(&self) {
        let export = self.export_dir.clone();
        let tx = match &self.tx { Some(t) => t.clone(), None => { let (t,_r)=mpsc::channel(); t } };
        let notify_flag = self.notify_on_process;
        let seed_clone = self.seed.clone();
        let deface = self.deface_cfg.clone();
        enqueue_export_processing(export, tx, notify_flag, seed_clone, deface);
    }

    // Handle an incoming message string (extracted from the UI update loop).
    // Extracted so tests can exercise UI state transitions without running egui.
    fn handle_message(&mut self, m: &str) {
        if m.starts_with("FATAL:NNG_BIND:") {
            if let Some(msg) = m.strip_prefix("FATAL:NNG_BIND:") {
                let text = format!("Critical: NNG bind failed: {}", msg);
                self.exit_requested = Some(text.clone());
                self.last_msg = text.clone();
                // show a toast and schedule exit in 4 seconds so user sees it
                self.add_toast(text, 4000);
                self.exit_at = Some(Instant::now() + Duration::from_secs(4));
                return;
            }
        }
        if m.starts_with("IPC:RECV:") {
            if let Some(text) = m.strip_prefix("IPC:RECV:") {
                let txt = text.trim().to_string();
                self.add_toast(format!("IPC: {}", txt), 4000);
                self.last_msg = format!("IPC: {}", txt);
                upload::log_rpc_debug(&format!("IPC received: {}", txt));
                if txt == "loaded" {
                    // Trigger processing of export dir when a sender notifies we're loaded
                    self.trigger_process_export();
                }
                return;
            }
        }
        if let Some(count) = m
            .strip_prefix("PROFILE:UNVERIFIED_COUNT:")
            .and_then(|value| value.parse::<usize>().ok())
        {
            if count > 0 {
                self.last_msg = format!(
                    "{} descriptive value(s) need review on the site",
                    count
                );
                self.add_toast(self.last_msg.clone(), 8000);
            }
            return;
        }
        if m.starts_with("PROFILE:UNVERIFIED:") {
            upload::log_rpc_debug(m);
            return;
        }
        if let Some(rest) = m.strip_prefix("ALLOW:RESULT:") {
            if let Some(error) = rest.strip_prefix("ERR:") {
                self.last_msg = format!("Could not record approvals on the site: {}", error);
                self.add_toast(self.last_msg.clone(), 8000);
                return;
            }
            let parts: Vec<&str> = rest.split('|').collect();
            if parts.len() == 4 {
                let marker = parts[0];
                let created = parts[1].parse::<usize>().unwrap_or(0);
                let existing = parts[2].parse::<usize>().unwrap_or(0);
                let rejected = parts[3].parse::<usize>().unwrap_or(0);
                let uid = marker.strip_prefix("SERIES:");
                for series in &mut self.ready_series {
                    if marker == "ALL" || uid == Some(series.series_uid.as_str()) {
                        series.descriptive_review_required = false;
                        series.unverified_values.clear();
                        self.descriptive_series_confirmed.insert(series.series_uid.clone());
                    }
                }
                self.last_msg = format!(
                    "Recorded descriptive values on the site: {} new, {} already allowed",
                    created, existing
                );
                self.add_toast(self.last_msg.clone(), 6000);
                if rejected > 0 {
                    self.add_toast(
                        format!(
                            "{} value(s) were rejected by the site and will be flagged again",
                            rejected
                        ),
                        8000,
                    );
                }
            }
            return;
        }
        if m == "DUPCHECK:START" {
            self.duplicate_refresh_in_progress = true;
            self.mark_duplicate_check_pending();
        } else if m == "DUPCHECK:DONE" {
            self.duplicate_refresh_in_progress = false;
        } else if m == "UPLOAD:RESET" {
            self.uploaded_series.clear();
            self.uploaded_studies.clear();
        } else if let Some(rest) = m.strip_prefix("UPLOAD:SERIES_DONE:") {
            let mut parts = rest.splitn(2, ':');
            if let Some(series_uid) = parts.next() {
                if !series_uid.trim().is_empty() {
                    self.uploaded_series.insert(series_uid.to_string());
                }
            }
        } else if let Some(study_key) = m.strip_prefix("UPLOAD:STUDY_DONE:") {
            let key = study_key.trim();
            if !key.is_empty() {
                self.uploaded_studies.insert(key.to_string());
            }
        } else if m == "done" {
            self.duplicate_refresh_in_progress = false;
            self.last_msg = "Processing complete".to_string();
            upload::log_rpc("Processing complete");
            self.processing_step = None;
            self.processing_progress = 0.0;
        } else if m == "PROC:DONE" {
            self.duplicate_refresh_in_progress = false;
            self.last_msg = "Processing complete".to_string();
            upload::log_rpc("Processing complete");
            self.processing_step = None;
            self.processing_progress = 0.0;
        } else if m == "scan_written" {
            self.duplicate_refresh_in_progress = false;
            // retrieve the parsed scan result stored by the background thread
            if let Some(v) = upload::take_last_scan() {
                self.ready_series = v;
                self.selected_series = vec![true; self.ready_series.len()];
                self.sync_burned_in_confirmations();
                self.sync_descriptive_confirmations();
                self.last_msg = "Ready-to-upload refreshed".to_string();
                upload::log_rpc_debug("Ready-to-upload refreshed (scan_written)");
            } else if let Ok(txt) = std::fs::read_to_string(upload::last_scan_path()) {
                // fallback: try reading the file if cache not available
                if let Ok(v) = serde_json::from_str::<Vec<SeriesInfo>>(&txt) {
                    self.ready_series = v;
                    self.selected_series = vec![true; self.ready_series.len()];
                    self.sync_burned_in_confirmations();
                    self.sync_descriptive_confirmations();
                    self.last_msg = "Ready-to-upload refreshed".to_string();
                }
            }
        } else if m.starts_with("duplicates_cleared:") {
            if let Some(n) = m.strip_prefix("duplicates_cleared:") {
                if let Ok(num) = n.parse::<usize>() {
                    self.last_msg = format!("Cleared {} duplicate files", num);
                }
            }
        } else if m.starts_with("LOGIN_USER:") {
            if let Some(name) = m.strip_prefix("LOGIN_USER:") {
                self.logged_in_user = Some(name.to_string());
                self.login_open = false;
                self.last_msg = format!("Logged in as {}", name);
            }
        } else if m == "TOKEN_VALIDATION_FAILED" {
            // Saved token could not be validated against the server (or the
            // server was unreachable within the startup timeout). Keep the
            // login panel open so the user can re-enter credentials.
            self.logged_in_user = None;
            self.login_open = true;
            self.last_msg = "Saved token could not be validated; please log in again.".to_string();
        } else if m.starts_with("PROC:STEP:") {
            if let Some(step) = m.strip_prefix("PROC:STEP:") {
                if is_duplicate_refresh_step(step) {
                    self.duplicate_refresh_in_progress = true;
                    self.mark_duplicate_check_pending();
                } else {
                    self.duplicate_refresh_in_progress = false;
                }
                upload::log_rpc_debug(&format!("Processing step: {}", step));
                self.processing_step = Some(step.to_string());
                self.last_msg = step.to_string();
            }
        } else if m.starts_with("PROC:PROG:") {
            if let Some(p) = m.strip_prefix("PROC:PROG:") {
                if let Ok(v) = p.parse::<f32>() {
                    upload::log_rpc_debug(&format!("Processing progress: {}", v));
                    self.processing_progress = v.clamp(0.0, 1.0);
                }
            }
        } else {
            self.processed.push(m.to_string());
            self.trim_processed_messages();
            self.last_msg = m.to_string();
        }
    }
}

impl eframe::App for AppState {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.log_window_open || self.about_open {
            self.refresh_log_cache(false);
        }

        // apply visuals based on saved theme
        if self.theme_dark {
            ui.set_visuals(egui::Visuals::dark());
        } else {
            ui.set_visuals(egui::Visuals::light());
        }

        CentralPanel::default().show(ui, |ui| {
            // Sticky header: stays fixed while the central content scrolls
            ui.horizontal(|ui| {
                ui.heading("Uploader (Rust)");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("About").clicked() {
                        self.about_open = !self.about_open;
                        if self.about_open {
                            self.last_msg = "About opened".to_string();
                            upload::log_rpc("About opened");
                        } else {
                            self.last_msg = "About closed".to_string();
                            upload::log_rpc("About closed");
                        }
                    }
                    if let Some(step) = &self.processing_step {
                        if !is_duplicate_refresh_step(step) {
                            let pct = (self.processing_progress * 100.0).clamp(0.0, 100.0);
                            let label = format!("{} — {:.0}%", step, pct);
                            ui.add(egui::ProgressBar::new(self.processing_progress).text(label));
                        }
                    }
                });
            });
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| {
                let dot_color = if self.logged_in_user.is_some() {
                    egui::Color32::from_rgb(46, 160, 67)
                } else {
                    egui::Color32::from_rgb(220, 38, 38)
                };
                let mut login_header = egui::text::LayoutJob::default();
                login_header.append(
                    "Login ",
                    0.0,
                    egui::TextFormat {
                        color: ui.visuals().strong_text_color(),
                        ..Default::default()
                    },
                );
                // Use ASCII 'o' as a status dot to avoid missing-glyph boxes.
                login_header.append(
                    "o",
                    0.0,
                    egui::TextFormat {
                        color: dot_color,
                        ..Default::default()
                    },
                );
                egui::CollapsingHeader::new(login_header).default_open(self.login_open).show(ui, |ui| {
                    let logged_in = self.logged_in_user.clone();
                    if let Some(name) = logged_in {
                        ui.horizontal(|ui| {
                            ui.label(format!("Logged in as: {}", name));
                            ui.add_space(8.0);
                            if ui.button("Logout").clicked() {
                                if upload::clear_api_token() {
                                    self.logged_in_user = None;
                                    self.login_open = true;
                                    self.last_msg = "Logged out".to_string();
                                } else {
                                    self.last_msg = "Failed to clear token".to_string();
                                }
                            }
                        });
                    } else {
                        ui.horizontal(|ui| {
                            ui.label("Username:");
                            ui.text_edit_singleline(&mut self.username);
                        });
                        // password field: pressing Enter should submit
                        ui.horizontal(|ui| {
                            ui.label("Password:");
                            let pw_resp = ui.add(egui::widgets::TextEdit::singleline(&mut self.password).password(true));
                            if pw_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                let user = self.username.clone();
                                let pass = self.password.clone();
                                self.spawn_login(user, pass);
                            }
                        });

                        if ui.button("Login").clicked() {
                            let user = self.username.clone();
                            let pass = self.password.clone();
                            self.spawn_login(user, pass);
                        }
                    }
                });

            ui.collapsing("Manual Actions", |ui| {
                if let Some(step) = &self.processing_step {
                    ui.label(format!("Step: {}", step));
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Process export (anonymize + notify)").clicked() {
                        self.trigger_process_export();
                    }
                    ui.add_space(8.0);
                    if ui.button("Import from folder").clicked() {
                        self.import_dialog_open = true;
                    }
                });

                // Import dialog (modal)
                if self.import_dialog_open {
                    egui::Window::new("Import from folder").collapsible(false).resizable(false).show(ui.ctx(), |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Source folder:");
                            if let Some(p) = &self.import_src {
                                ui.label(p.display().to_string());
                            } else {
                                ui.label("(none selected)");
                            }
                            if ui.button("Select...").clicked() {
                                if let Some(src) = FileDialog::new().pick_folder() {
                                    self.import_src = Some(src);
                                }
                            }
                        });

                        ui.horizontal(|ui| {
                            ui.checkbox(&mut self.move_files, "Move files (don't keep originals)");
                            let mut depth = self.recurse_depth;
                            let resp = ui.add(egui::widgets::DragValue::new(&mut depth).range(-1..=100).speed(1.0));
                            if resp.changed() { self.recurse_depth = depth; }
                            ui.label("Recursion depth (-1 = infinite)");
                        });

                        ui.horizontal(|ui| {
                            ui.label("Extension filter (empty = attempt all files as DICOM):");
                            ui.text_edit_singleline(&mut self.ext_filter);
                        });

                        ui.horizontal(|ui| {
                            if ui.button("Start Import").clicked() {
                                if let Some(src) = self.import_src.clone() {
                                    let do_move = self.move_files;
                                    let seed_clone = self.seed.clone();
                                    let depth = self.recurse_depth;
                                    let ext = self.ext_filter.clone();
                                    let export = self.export_dir.clone();
                                    let tx = match &self.tx { Some(t) => t.clone(), None => { let (t,_r)=mpsc::channel(); t } };

                                    thread::spawn(move || {
                                        // collect files (optionally recurse with depth)
                                        let mut stack: Vec<(PathBuf, i32)> = vec![(src.clone(), depth)];
                                        let mut found: Vec<PathBuf> = Vec::new();
                                        let mut copied_files: Vec<PathBuf> = Vec::new();

                                        while let Some((dir, dleft)) = stack.pop() {
                                            if let Ok(entries) = fs::read_dir(&dir) {
                                                for e in entries.flatten() {
                                                    let p = e.path();
                                                    if p.is_dir() && (dleft != 0) {
                                                        let next = if dleft > 0 { dleft - 1 } else { dleft };
                                                        stack.push((p, next));
                                                    } else if p.is_file() {
                                                        if ext.is_empty() {
                                                            found.push(p);
                                                        } else if let Some(exts) = p.extension().and_then(|s| s.to_str()) {
                                                            if exts.eq_ignore_ascii_case(&ext) {
                                                                found.push(p);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }

                                        if found.is_empty() {
                                            let _ = tx.send("No .dcm files found in selected folder".to_string());
                                        } else {
                                            for p in found {
                                                let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("file").to_string();
                                                let dest = export.join(&fname);
                                                if do_move {
                                                    match fs::rename(&p, &dest) {
                                                        Ok(_) => { let _ = tx.send(format!("Moved {} -> {}", p.display(), dest.display())); copied_files.push(dest.clone()); }
                                                        Err(_) => match fs::copy(&p, &dest) {
                                                            Ok(_) => {
                                                                let _ = fs::remove_file(&p);
                                                                let _ = tx.send(format!("Copied+removed {} -> {}", p.display(), dest.display()));
                                                                copied_files.push(dest.clone());
                                                            }
                                                            Err(e) => { let _ = tx.send(format!("Failed to move {}: {}", p.display(), e)); }
                                                        }
                                                    }
                                                } else {
                                                    match fs::copy(&p, &dest) {
                                                        Ok(_) => { let _ = tx.send(format!("Copied {} -> {}", p.display(), dest.display())); copied_files.push(dest.clone()); }
                                                        Err(e) => { let _ = tx.send(format!("Failed to copy {}: {}", p.display(), e)); }
                                                    }
                                                }
                                            }

                                            if !copied_files.is_empty() {
                                                let anon_dir = export.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from(".")).join("anon");
                                                let to_process: Vec<PathBuf> = copied_files.into_iter().filter(|p| {
                                                    if ext.is_empty() { true } else { p.extension().and_then(|s| s.to_str()).map(|s| s.eq_ignore_ascii_case(&ext)).unwrap_or(false) }
                                                }).collect();
                                                let total = to_process.len();
                                                if total > 0 {
                                                    // Defer anonymization to the processing queue so imports
                                                    // that arrive in quick succession are coalesced. Send an
                                                    // IPC-like message that will trigger `trigger_process_export()`
                                                    // in the main thread which moves export -> processing and
                                                    // enqueues the run.
                                                    let _ = tx.send("IPC:RECV:loaded".to_string());
                                                }
                                            }

                                                // If we moved files from the source, prune any empty directories left behind (best-effort).
                                                if do_move {
                                                    // Recursively remove empty directories under `src`, but do not remove `src` itself.
                                                    fn remove_empty_dirs(path: &std::path::Path, root: &std::path::Path) {
                                                        if let Ok(entries) = fs::read_dir(path) {
                                                            for e in entries.flatten() {
                                                                let p = e.path();
                                                                if p.is_dir() {
                                                                    remove_empty_dirs(&p, root);
                                                                }
                                                            }
                                                        }
                                                        if path != root {
                                                            if fs::read_dir(path).map(|mut it| it.next().is_none()).unwrap_or(false) {
                                                                let _ = fs::remove_dir(path);
                                                            }
                                                        }
                                                    }
                                                    remove_empty_dirs(&src, &src);
                                                }
                                        }

                                        let _ = tx.send("done".to_string());
                                    });

                                    self.import_dialog_open = false;
                                } else {
                                    self.last_msg = "No folder selected".to_string();
                                }
                            }

                            if ui.button("Cancel").clicked() {
                                self.import_dialog_open = false;
                            }
                        });
                    });
                }

            });
            // Temporarily take ownership of the receiver so `handle_message` can
            // mutably borrow `self` while we drain pending messages.
            if let Some(rx) = self.rx.take() {
                let mut drained = 0usize;
                while drained < MAX_UI_MESSAGES_PER_FRAME {
                    match rx.try_recv() {
                        Ok(m) => {
                            self.handle_message(&m);
                            drained += 1;
                        }
                        Err(_) => break,
                    }
                }
                if drained == MAX_UI_MESSAGES_PER_FRAME {
                    // Keep pumping quickly if there is a backlog without stalling a frame.
                    ui.ctx().request_repaint();
                }
                self.rx = Some(rx);
            }

            // If a fatal exit was requested (e.g., NNG bind failure), exit after the scheduled delay.
            if let Some(at) = self.exit_at {
                if Instant::now() >= at {
                    std::process::exit(1);
                }
            }


            ui.separator();
            ui.collapsing("Ready to Upload", |ui| {
                ui.horizontal_wrapped(|ui| {
                    if !self.metadata_select_mode {
                        if ui.add(egui::Button::new("Upload anonymized files").fill(egui::Color32::from_rgb(0,150,60))).clicked() {
                            let blocked_burned_in = self.unconfirmed_burned_in_series();
                            if !blocked_burned_in.is_empty() {
                                self.last_msg = format!(
                                    "Upload blocked: {} series require Burned In Annotation confirmation",
                                    blocked_burned_in.len()
                                );
                                self.add_toast(
                                    "Confirm burned-in patient details have been removed for flagged series before uploading.".to_string(),
                                    5000,
                                );
                                return;
                            }
                            let blocked_descriptive = self.unconfirmed_descriptive_series();
                            if !blocked_descriptive.is_empty() {
                                self.last_msg = format!(
                                    "Upload blocked: {} series require descriptive metadata approval",
                                    blocked_descriptive.len()
                                );
                                self.add_toast(
                                    "Approve preserved descriptive fields for flagged series before uploading.".to_string(),
                                    5000,
                                );
                                return;
                            }
                            let anon_dir = self.anon_dir();
                            let tx = match &self.tx { Some(t) => t.clone(), None => { let (t,_r)=mpsc::channel(); t } };
                                self.uploaded_series.clear();
                                self.uploaded_studies.clear();
                                self.last_msg = "Uploading anonymized files".to_string();
                                let _ = tx.send("UPLOAD:RESET".to_string());
                            let _ = tx.send("PROC:STEP:Uploading anonymized files".to_string());
                            let _ = tx.send(format!("PROC:PROG:{}", 0.0));
                            thread::spawn(move || {
                                match upload_anon_dir(&anon_dir, None, Some(tx.clone())) {
                                    Ok(res) => {
                                        let _ = tx.send(format!("Uploaded: {}", res.uploaded.len()));
                                        let _ = tx.send(format!("Duplicates: {}", res.duplicates.len()));
                                        let _ = tx.send(format!("Failed: {}", res.failed.len()));
                                    }
                                    Err(e) => {
                                        let _ = tx.send(format!("Upload failed: {}", e));
                                    }
                                }
                                let _ = tx.send("done".to_string());
                            });
                        }
                        ui.add_space(8.0);
                        if ui.button("Start New Patient").clicked() {
                            self.generate_new_seed();
                        }
                        ui.add_space(8.0);
                        if ui.button("Refresh ready-to-upload").clicked() {
                            let anon_dir = self.anon_dir();
                            let tx = match &self.tx { Some(t) => t.clone(), None => { let (t,_r)=mpsc::channel(); t } };
                            thread::spawn(move || {
                                if let Err(e) = request_scan(&anon_dir, Some(tx.clone())) {
                                    let _ = tx.send(format!("Scan failed: {}", e));
                                }
                                let _ = tx.send("done".to_string());
                            });
                        }
                        ui.add_space(8.0);
                        if ui.button("Refresh duplicate checks").clicked() {
                            let anon_dir = self.anon_dir();
                            let tx = match &self.tx { Some(t) => t.clone(), None => { let (t,_r)=mpsc::channel(); t } };
                            self.duplicate_refresh_in_progress = true;
                            let _ = tx.send("DUPCHECK:START".to_string());
                            thread::spawn(move || {
                                upload::clear_duplicate_lookup_cache();
                                match upload::refresh_duplicates_for_ready_force(&anon_dir, Some(tx.clone())) {
                                    Ok(new_series) => {
                                        if let Ok(json2) = serde_json::to_string(&new_series) {
                                            upload::store_last_scan(new_series.clone());
                                            let _ = upload::write_last_scan_file(&json2);
                                            let _ = tx.send("scan_written".to_string());
                                        }
                                    }
                                    Err(e) => {
                                        let _ = tx.send(format!("Duplicate refresh failed: {}", e));
                                    }
                                }
                                let _ = tx.send("DUPCHECK:DONE".to_string());
                                let _ = tx.send("done".to_string());
                            });
                        }
                        ui.add_space(8.0);
                        if ui.button("Compare selected metadata").clicked() {
                            self.metadata_select_mode = true;
                            self.selected_files_for_meta.clear();
                            self.last_msg = "Select files for metadata compare".to_string();
                        }
                        if self.duplicate_refresh_in_progress {
                            ui.add_space(6.0);
                            ui.add(egui::Spinner::new());
                            ui.label(egui::RichText::new("Checking duplicates...").small().color(duplicate_status_color()));
                        }
                        ui.add_space(8.0);
                        if ui.small_button("Clear duplicates").clicked() {
                            let anon_dir = self.anon_dir();
                            let tx = match &self.tx { Some(t) => t.clone(), None => { let (t,_r)=mpsc::channel(); t } };
                            thread::spawn(move || {
                                match upload::refresh_duplicates_for_ready(&anon_dir, Some(tx.clone())) {
                                    Ok(series) => {
                                        let mut deleted = 0usize;
                                        let total_dup: usize = series.iter().map(|s| s.files.iter().filter(|f| f.is_duplicate).count()).sum();
                                        if total_dup > 0 {
                                            let _ = tx.send("PROC:STEP:Removing duplicates".to_string());
                                            let _ = tx.send(format!("PROC:PROG:{}", 0.0));
                                        }
                                        let mut processed_dup = 0usize;
                                        let dup_report_interval = std::cmp::max(1, total_dup / 50);
                                        for s in &series {
                                            for f in &s.files {
                                                if f.is_duplicate {
                                                    if std::fs::remove_file(&f.path).is_ok() {
                                                        upload::remove_ready_file(&f.path);
                                                        upload::log_rpc_debug(&format!("Deleted duplicate file: {}", f.path.display()));
                                                        deleted += 1;
                                                    } else {
                                                        upload::log_rpc_warn(&format!("Failed to delete duplicate file: {}", f.path.display()));
                                                    }
                                                    processed_dup = processed_dup.saturating_add(1);
                                                    if total_dup > 0 {
                                                        if (processed_dup % dup_report_interval == 0) || (processed_dup == total_dup) {
                                                            let prog = (processed_dup as f32 / total_dup as f32).clamp(0.0, 1.0);
                                                            let _ = tx.send(format!("PROC:PROG:{}", prog));
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        let new_series = upload::snapshot_ready_series(&anon_dir);
                                        if let Ok(json2) = serde_json::to_string(&new_series) {
                                            upload::store_last_scan(new_series.clone());
                                            let _ = upload::write_last_scan_file(&json2);
                                            let _ = tx.send("scan_written".to_string());
                                        }
                                        let _ = tx.send(format!("duplicates_cleared:{}", deleted));
                                    }
                                    Err(e) => {
                                        let _ = tx.send(format!("Clear duplicates failed: {}", e));
                                    }
                                }
                                let _ = tx.send("done".to_string());
                            });
                        }
                        ui.add_space(6.0);
                        if ui.small_button("Remove all").clicked() {
                            self.confirm_remove_all = true;
                            self.last_msg = "Confirm remove all files...".to_string();
                        }
                    } else {
                        if ui.button("Launch metadata viewer").clicked() {
                            let mut paths: Vec<String> = Vec::new();
                            for series in &self.ready_series {
                                for f in &series.files {
                                    let pstr = f.path.to_string_lossy().to_string();
                                    if self.selected_files_for_meta.contains(&pstr) {
                                        paths.push(pstr);
                                    }
                                }
                            }
                            if paths.is_empty() {
                                self.last_msg = "No files selected for metadata compare".to_string();
                            } else {
                                match std::env::current_exe() {
                                    Ok(exe) => {
                                        let mut cmd = Command::new(exe);
                                        cmd.arg("--meta-view");
                                        for p in paths { cmd.arg(p); }
                                        match cmd.spawn() {
                                            Ok(_) => { self.last_msg = "Launched metadata viewer".to_string(); self.metadata_select_mode = false; }
                                            Err(e) => { self.last_msg = format!("Failed to launch metadata viewer: {}", e); }
                                        }
                                    }
                                    Err(e) => { self.last_msg = format!("Failed to find executable: {}", e); }
                                }
                            }
                        }
                        if ui.button("Cancel compare").clicked() {
                            self.metadata_select_mode = false;
                            self.selected_files_for_meta.clear();
                            self.last_msg = "Metadata compare cancelled".to_string();
                        }
                    }
                });
                ui.separator();
                let ready_total_files: usize = self.ready_series.iter().map(|s| s.files.len()).sum();
                let ready_total_bytes: u64 = self.ready_series.iter().map(|s| s.total_bytes).sum();
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "Summary: {} files, {} total",
                        ready_total_files,
                        human_size(ready_total_bytes)
                    ));
                    let pending_descriptive = self
                        .ready_series
                        .iter()
                        .filter(|s| {
                            s.descriptive_review_required
                                && !self.descriptive_series_confirmed.contains(&s.series_uid)
                        })
                        .count();
                    if pending_descriptive > 0 {
                        if ui
                            .button(format!(
                                "Approve all {pending_descriptive} flagged descriptive field(s)"
                            ))
                            .on_hover_text(
                                "Approve the preserved study/series/protocol text for every \
                                 flagged series at once. Review the values shown under each \
                                 series first.",
                            )
                            .clicked()
                        {
                            let uids: Vec<String> = self
                                .ready_series
                                .iter()
                                .filter(|s| s.descriptive_review_required)
                                .map(|s| s.series_uid.clone())
                                .collect();
                            let values: Vec<upload::UnverifiedValue> = self
                                .ready_series
                                .iter()
                                .filter(|s| s.descriptive_review_required)
                                .flat_map(|s| s.unverified_values.clone())
                                .collect();
                            self.descriptive_series_confirmed.extend(uids);
                            self.last_msg = format!(
                                "Approved descriptive fields for {pending_descriptive} series"
                            );
                            self.submit_value_approvals("ALL".to_string(), values);
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Collapse all").clicked() {
                            self.studies_collapsed = Some(false);
                        }
                        if ui.small_button("Expand all").clicked() {
                            self.studies_collapsed = Some(true);
                        }
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Study order:");
                    egui::ComboBox::from_id_salt("study-sort-mode")
                        .selected_text(self.study_sort_mode.label())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.study_sort_mode, StudySortMode::LoadedOrder, StudySortMode::LoadedOrder.label());
                            ui.selectable_value(&mut self.study_sort_mode, StudySortMode::StudyDate, StudySortMode::StudyDate.label());
                            ui.selectable_value(&mut self.study_sort_mode, StudySortMode::PatientName, StudySortMode::PatientName.label());
                            ui.selectable_value(&mut self.study_sort_mode, StudySortMode::Examination, StudySortMode::Examination.label());
                            ui.selectable_value(&mut self.study_sort_mode, StudySortMode::StudyUid, StudySortMode::StudyUid.label());
                        });
                    if ui.small_button(self.study_sort_direction.label()).clicked() {
                        self.study_sort_direction = match self.study_sort_direction {
                            SortDirection::Asc => SortDirection::Desc,
                            SortDirection::Desc => SortDirection::Asc,
                        };
                    }
                    ui.add_space(12.0);
                    ui.label("Series order:");
                    egui::ComboBox::from_id_salt("series-sort-mode")
                        .selected_text(self.series_sort_mode.label())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.series_sort_mode, SeriesSortMode::LoadedOrder, SeriesSortMode::LoadedOrder.label());
                            ui.selectable_value(&mut self.series_sort_mode, SeriesSortMode::SeriesNumber, SeriesSortMode::SeriesNumber.label());
                            ui.selectable_value(&mut self.series_sort_mode, SeriesSortMode::Modality, SeriesSortMode::Modality.label());
                            ui.selectable_value(&mut self.series_sort_mode, SeriesSortMode::Description, SeriesSortMode::Description.label());
                            ui.selectable_value(&mut self.series_sort_mode, SeriesSortMode::FileName, SeriesSortMode::FileName.label());
                        });
                    if ui.small_button(self.series_sort_direction.label()).clicked() {
                        self.series_sort_direction = match self.series_sort_direction {
                            SortDirection::Asc => SortDirection::Desc,
                            SortDirection::Desc => SortDirection::Asc,
                        };
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                    let mut study_groups: Vec<(String, Vec<usize>)> = Vec::new();
                    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
                    for si in 0..self.ready_series.len() {
                        let s = &self.ready_series[si];
                        let key = upload::study_group_key(s);
                        if let Some(&gi) = seen.get(&key) {
                            study_groups[gi].1.push(si);
                        } else {
                            let gi = study_groups.len();
                            seen.insert(key.clone(), gi);
                            study_groups.push((key, vec![si]));
                        }
                    }

                    study_groups.sort_by(|(a_key, a_indices), (b_key, b_indices)| {
                        let a = &self.ready_series[a_indices[0]];
                        let b = &self.ready_series[b_indices[0]];
                        compare_study_series_with_direction(a, b, self.study_sort_mode, self.study_sort_direction).then_with(|| a_key.cmp(b_key))
                    });

                    for (group_key, series_indices) in &study_groups {
                        let mut sorted_series_indices = series_indices.clone();
                        sorted_series_indices.sort_by(|a, b| compare_series_entries(&self.ready_series[*a], &self.ready_series[*b], self.series_sort_mode, self.series_sort_direction));

                        let first = &self.ready_series[sorted_series_indices[0]];
                        let study_loaded_order = sorted_series_indices
                            .iter()
                            .map(|&si| self.ready_series[si].loaded_order)
                            .min()
                            .unwrap_or(0);
                        let study_all_paths: Vec<String> = sorted_series_indices
                            .iter()
                            .flat_map(|&si| self.ready_series[si].files.iter().map(|f| f.path.to_string_lossy().to_string()))
                            .collect();
                        let study_id = ui.make_persistent_id(format!("study-{}", group_key));
                        let mut cs = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), study_id, true);
                        if let Some(open) = self.studies_collapsed {
                            cs.set_open(open);
                        }

                        let uploaded_series_count = sorted_series_indices
                            .iter()
                            .filter(|&&si| self.uploaded_series.contains(&self.ready_series[si].series_uid))
                            .count();
                        let study_uploaded = self.uploaded_studies.contains(group_key) || (uploaded_series_count == sorted_series_indices.len() && !sorted_series_indices.is_empty());
                        let study_checked_series = sorted_series_indices
                            .iter()
                            .filter(|&&si| {
                                let s = &self.ready_series[si];
                                !s.files.is_empty() && s.duplicate_checked_files >= s.files.len()
                            })
                            .count();
                        let study_total_series = sorted_series_indices.len();

                        let study_header = format!(
                            "Study: {}{}",
                            first.study_date.as_deref().unwrap_or("date unknown"),
                            first.examination.as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .map(|s| format!(" — {}", s))
                                .unwrap_or_default(),
                        );

                        cs.show_header(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.strong(&study_header);
                                    if study_loaded_order > 0 {
                                        ui.label(egui::RichText::new(format!("load #{}", study_loaded_order)).weak().small());
                                    }
                                    if study_uploaded {
                                        ui.colored_label(egui::Color32::from_rgb(46, 160, 67), "Uploaded");
                                    } else if uploaded_series_count > 0 {
                                        ui.colored_label(duplicate_status_color(), format!("Uploading {} / {} series", uploaded_series_count, sorted_series_indices.len()));
                                    }
                                    if study_total_series > 0 {
                                        if study_checked_series >= study_total_series {
                                            ui.colored_label(egui::Color32::from_rgb(46, 160, 67), "Dup check complete");
                                        } else if self.duplicate_refresh_in_progress {
                                            ui.colored_label(
                                                duplicate_status_color(),
                                                format!("Dup check {} / {} series", study_checked_series, study_total_series),
                                            );
                                        } else {
                                            ui.label(
                                                egui::RichText::new(format!("Dup check {} / {} series", study_checked_series, study_total_series))
                                                    .weak()
                                                    .small(),
                                            );
                                        }
                                    }
                                    if ui.small_button("View study").clicked() {
                                        self.launch_diviz(study_all_paths.clone());
                                    }
                                });
                            })
                            .body(|ui| {
                                for &si in &sorted_series_indices {
                                    let series = self.ready_series[si].clone();
                                    let mut checked = *self.selected_series.get(si).unwrap_or(&true);
                                    ui.horizontal(|ui| {
                                        let desc = series.series_description.as_deref()
                                            .filter(|s| !s.trim().is_empty())
                                            .unwrap_or_else(|| series.series_number.as_deref().unwrap_or("Series"));
                                        let header = format!(
                                            "{} — {} — {} files — {}{}",
                                            series.modality.as_deref().unwrap_or("?"),
                                            desc,
                                            series.file_count,
                                            human_size(series.total_bytes),
                                            series.series_number.as_deref().map(|s| format!(" [series #{}]", s)).unwrap_or_default()
                                        );
                                        if ui.checkbox(&mut checked, header).changed() {
                                            if si < self.selected_series.len() { self.selected_series[si] = checked; }
                                        }
                                        if series.loaded_order > 0 {
                                            ui.label(egui::RichText::new(format!("load #{}", series.loaded_order)).weak().small());
                                        }
                                        ui.add_space(8.0);
                                        if self.uploaded_series.contains(&series.series_uid) {
                                            ui.colored_label(egui::Color32::from_rgb(46, 160, 67), "Uploaded");
                                        } else if !series.duplicate_series_urls.is_empty() {
                                            ui.colored_label(duplicate_status_color(), "Matched on server");
                                        }
                                        if series.burned_in_annotation_detected {
                                            ui.colored_label(
                                                egui::Color32::from_rgb(220, 140, 0),
                                                "Burned-in flag",
                                            );
                                        }
                                        if series.descriptive_review_required {
                                            ui.colored_label(
                                                egui::Color32::from_rgb(196, 172, 96),
                                                "Review descriptive fields",
                                            );
                                        }
                                        if !series.files.is_empty() {
                                            if series.duplicate_checked_files >= series.files.len() {
                                                ui.colored_label(egui::Color32::from_rgb(46, 160, 67), "Checked");
                                            } else if self.duplicate_refresh_in_progress {
                                                ui.colored_label(
                                                    duplicate_status_color(),
                                                    format!("Checking {} / {}", series.duplicate_checked_files, series.files.len()),
                                                );
                                            } else {
                                                ui.label(
                                                    egui::RichText::new(format!("Awaiting check {} / {}", series.duplicate_checked_files, series.files.len()))
                                                        .weak()
                                                        .small(),
                                                );
                                            }
                                        }
                                        if !series.duplicate_series_urls.is_empty() {
                                            let url = series.duplicate_series_urls.get(0).cloned().unwrap_or_default();
                                            if ui.small_button("View on server").clicked() {
                                                if url.starts_with("https://") || url.starts_with("http://") {
                                                    #[cfg(target_os = "windows")]
                                                    let _ = std::process::Command::new("explorer").arg(url.clone()).spawn();
                                                    #[cfg(target_os = "macos")]
                                                    let _ = std::process::Command::new("open").arg(url.clone()).spawn();
                                                    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                                                    let _ = std::process::Command::new("xdg-open").arg(url.clone()).spawn();
                                                } else if url.is_empty() {
                                                    self.last_msg = "No duplicate URL available".to_string();
                                                } else {
                                                    self.last_msg = "Blocked unsafe duplicate URL scheme".to_string();
                                                }
                                            }
                                        } else {
                                            let base = upload::base_site_url();
                                            let uploads = format!("{}/atlas/uploads", base.trim_end_matches('/'));
                                            if ui.small_button("Open uploads").clicked() {
                                                if uploads.starts_with("https://") || uploads.starts_with("http://") {
                                                    #[cfg(target_os = "windows")]
                                                    let _ = std::process::Command::new("explorer").arg(uploads.clone()).spawn();
                                                    #[cfg(target_os = "macos")]
                                                    let _ = std::process::Command::new("open").arg(uploads.clone()).spawn();
                                                    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                                                    let _ = std::process::Command::new("xdg-open").arg(uploads.clone()).spawn();
                                                } else {
                                                    self.last_msg = "Blocked unsafe base URL scheme".to_string();
                                                }
                                            }
                                        }
                                    });
                                    if !series.duplicate_series_urls.is_empty() {
                                        ui.colored_label(duplicate_status_color(), format!("{} duplicate(s) found on server", series.duplicate_series_urls.len()));
                                        if let Some(u) = series.duplicate_series_urls.get(0) {
                                            ui.label(u);
                                        }
                                    }
                                    if series.burned_in_annotation_detected {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.colored_label(
                                                egui::Color32::from_rgb(220, 140, 0),
                                                "Warning: Burned In Annotation=YES detected in this series.",
                                            );
                                            let mut confirmed = self
                                                .burned_in_series_confirmed
                                                .contains(&series.series_uid);
                                            if ui
                                                .checkbox(
                                                    &mut confirmed,
                                                    "I confirm any burned-in patient details have been removed",
                                                )
                                                .changed()
                                            {
                                                if confirmed {
                                                    self.burned_in_series_confirmed
                                                        .insert(series.series_uid.clone());
                                                } else {
                                                    self.burned_in_series_confirmed
                                                        .remove(&series.series_uid);
                                                }
                                            }
                                        });
                                    }
                                    if series.descriptive_review_required {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.colored_label(
                                                egui::Color32::from_rgb(196, 172, 96),
                                                "Warning: preserved descriptive metadata requires manual approval.",
                                            );
                                            let mut approved = self
                                                .descriptive_series_confirmed
                                                .contains(&series.series_uid);
                                            if ui
                                                .checkbox(
                                                    &mut approved,
                                                    "I approve these values for upload and record them on the site",
                                                )
                                                .changed()
                                            {
                                                if approved {
                                                    self.descriptive_series_confirmed
                                                        .insert(series.series_uid.clone());
                                                    let values =
                                                        series.unverified_values.clone();
                                                    let marker =
                                                        format!("SERIES:{}", series.series_uid);
                                                    self.submit_value_approvals(marker, values);
                                                } else {
                                                    self.descriptive_series_confirmed
                                                        .remove(&series.series_uid);
                                                }
                                            }
                                        });
                                        if !series.unverified_values.is_empty() {
                                            ui.label(
                                                egui::RichText::new(
                                                    "Not yet cleared on the site:",
                                                )
                                                .weak()
                                                .small(),
                                            );
                                            for item in &series.unverified_values {
                                                ui.label(format!(
                                                    "{}: {}",
                                                    descriptive_tag_label(&item.tag),
                                                    item.value
                                                ));
                                            }
                                        }
                                    }
                                    egui::CollapsingHeader::new(format!("Files ({})", series.files.len()))
                                        .default_open(false)
                                        .id_salt(format!("files-{}", si))
                                        .show(ui, |ui| {
                                            for f in &series.files {
                                                ui.horizontal(|ui| {
                                                    let pstr = f.path.to_string_lossy().to_string();
                                                    if self.metadata_select_mode {
                                                        let mut sel = self.selected_files_for_meta.contains(&pstr);
                                                        if ui.checkbox(&mut sel, "").changed() {
                                                            if sel { self.selected_files_for_meta.insert(pstr.clone()); } else { self.selected_files_for_meta.remove(&pstr); }
                                                        }
                                                    } else {
                                                        ui.add_space(16.0);
                                                    }
                                                    if f.is_duplicate {
                                                        ui.colored_label(egui::Color32::LIGHT_RED, "DUP");
                                                    }
                                                    ui.label(f.path.file_name().and_then(|s| s.to_str()).unwrap_or("file"));
                                                    if ui.small_button("View meta").clicked() {
                                                        match std::env::current_exe() {
                                                            Ok(exe) => {
                                                                match Command::new(exe).arg("--meta-view").arg(pstr.clone()).spawn() {
                                                                    Ok(_) => { self.last_msg = format!("Opened metadata viewer for {}", f.path.display()); }
                                                                    Err(e) => { self.last_msg = format!("Failed to spawn viewer: {}", e); }
                                                                }
                                                            }
                                                            Err(e) => { self.last_msg = format!("Failed to locate executable: {}", e); }
                                                        }
                                                    }
                                                    ui.label(format!("hash: {}", f.hash));
                                                });
                                            }
                                        });
                                    ui.horizontal(|ui| {
                                        let split_open = self.split_series_open == Some(si);
                                        let split_label = if split_open { "Cancel split" } else { "Split…" };
                                        if ui.small_button(split_label).clicked() {
                                            if split_open {
                                                self.split_series_open = None;
                                            } else {
                                                self.split_series_open = Some(si);
                                                if self.split_tag_input.is_empty() {
                                                    self.split_tag_input = "ImageType".to_string();
                                                }
                                            }
                                        }
                                        if ui.small_button("View series").clicked() {
                                            let paths: Vec<String> = series.files.iter().map(|f| f.path.to_string_lossy().to_string()).collect();
                                            self.launch_diviz(paths);
                                        }

                                        if ui.add(egui::Button::new("Delete series").fill(egui::Color32::from_rgb(170, 35, 35))).clicked() {
                                            let to_delete: Vec<std::path::PathBuf> = series.files.iter().map(|f| f.path.clone()).collect();
                                            let anon_dir = self.anon_dir();
                                            let tx = match &self.tx { Some(t) => t.clone(), None => { let (t,_r)=mpsc::channel(); t } };
                                            thread::spawn(move || {
                                                let mut deleted = 0usize;
                                                for p in &to_delete {
                                                    if std::fs::remove_file(p).is_ok() {
                                                        upload::remove_ready_file(p);
                                                        deleted = deleted.saturating_add(1);
                                                    }
                                                }
                                                let new_series = upload::snapshot_ready_series(&anon_dir);
                                                if let Ok(json2) = serde_json::to_string(&new_series) {
                                                    upload::store_last_scan(new_series.clone());
                                                    let _ = std::fs::write(".last_scan.json", &json2);
                                                    let _ = tx.send("scan_written".to_string());
                                                }
                                                let _ = tx.send(format!("Deleted series files: {}", deleted));
                                                let _ = tx.send("done".to_string());
                                            });
                                        }
                                    });

                                    if self.split_series_open == Some(si) {
                                        egui::Frame::NONE
                                            .fill(if self.theme_dark {
                                                egui::Color32::from_rgb(40, 40, 55)
                                            } else {
                                                egui::Color32::from_rgb(225, 225, 240)
                                            })
                                            .inner_margin(egui::Margin::same(6))
                                            .show(ui, |ui| {
                                                ui.label("Split series by DICOM tag value");
                                                ui.horizontal(|ui| {
                                                    for preset in &["ImageType", "EchoNumbers", "DiffusionBValue", "TemporalPositionIdentifier", "TriggerTime"] {
                                                        if ui.small_button(*preset).clicked() {
                                                            self.split_tag_input = preset.to_string();
                                                        }
                                                    }
                                                });
                                                ui.horizontal(|ui| {
                                                    ui.label("Tag keyword:");
                                                    ui.text_edit_singleline(&mut self.split_tag_input);
                                                    let can_split = !self.split_tag_input.trim().is_empty() && series.files.len() > 1;
                                                    if ui.add_enabled(can_split, egui::Button::new("Split")).clicked() {
                                                        let tag_kw = self.split_tag_input.trim().to_string();
                                                        let paths: Vec<std::path::PathBuf> = series.files.iter().map(|f| f.path.clone()).collect();
                                                        let anon_dir = self.anon_dir();
                                                        let tx = match &self.tx { Some(t) => t.clone(), None => { let (t,_r)=mpsc::channel(); t } };
                                                        self.split_series_open = None;
                                                        thread::spawn(move || {
                                                            match upload::split_series_by_tag(&paths, &tag_kw) {
                                                                Ok(n) => {
                                                                    let _ = tx.send(format!("Split: {} sub-series created by {}", n, tag_kw));
                                                                    let new_series = upload::snapshot_ready_series(&anon_dir);
                                                                    if let Ok(json2) = serde_json::to_string(&new_series) {
                                                                        upload::store_last_scan(new_series.clone());
                                                                        let _ = std::fs::write(".last_scan.json", &json2);
                                                                        let _ = tx.send("scan_written".to_string());
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    let _ = tx.send(format!("Split failed: {}", e));
                                                                }
                                                            }
                                                            let _ = tx.send("done".to_string());
                                                        });
                                                    }
                                                });
                                            });
                                    }

                                    ui.separator();
                                }
                            });
                        ui.add_space(4.0);
                    }
                    self.studies_collapsed = None;
                });
            });

            ui.collapsing("Settings", |ui| {
                ui.label("Server settings:");
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.base_url_mode, 0, "Production (https://www.penracourses.org.uk)");
                    ui.radio_value(&mut self.base_url_mode, 1, "Development (http://localhost:8080)");
                });
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.base_url_mode, 2, "Custom");
                    ui.text_edit_singleline(&mut self.custom_base_url);
                });
                ui.checkbox(&mut self.skip_ssl, "Disable SSL verification (unsafe)");
                // Deface faces on the anonymised output. The original pixel
                // hash is preserved for duplicate detection.
                let mut deface_changed = ui
                    .checkbox(
                        &mut self.deface_cfg.enabled,
                        "Deface faces (blank facial voxels)",
                    )
                    .on_hover_text(
                        "Reconstructs each series in 3D and blanks facial voxels. Duplicate \
                         detection still uses the original (pre-deface) pixel hash.",
                    )
                    .changed();
                if self.deface_cfg.enabled {
                    ui.horizontal(|ui| {
                        ui.label("Backend:");
                        let mut backend = self.deface_cfg.backend;
                        deface_changed |= ui
                            .selectable_value(
                                &mut backend,
                                DefaceBackendChoice::Geometric,
                                "Geometric",
                            )
                            .on_hover_text("Fast principal-axis cut (no models)")
                            .clicked();
                        deface_changed |= ui
                            .selectable_value(
                                &mut backend,
                                DefaceBackendChoice::Segmentation,
                                "Segmentation",
                            )
                            .on_hover_text(
                                "In-house head/brain segmentation; cut in front of the brain",
                            )
                            .clicked();
                        self.deface_cfg.backend = backend;
                    });
                    if self.deface_cfg.backend == DefaceBackendChoice::Segmentation {
                        ui.horizontal(|ui| {
                            ui.label("Region:");
                            let mut region = self.deface_cfg.region;
                            deface_changed |= ui
                                .selectable_value(&mut region, diface_rs::MaskRegion::Face, "Face")
                                .on_hover_text("Flat anterior cut in front of the brain")
                                .clicked();
                            deface_changed |= ui
                                .selectable_value(
                                    &mut region,
                                    diface_rs::MaskRegion::ExternalSoftTissue,
                                    "Deflesh",
                                )
                                .on_hover_text(
                                    "Remove external soft tissue/bone (scalp/face/table)",
                                )
                                .clicked();
                            self.deface_cfg.region = region;
                        });
                        if self.deface_cfg.region == diface_rs::MaskRegion::Face {
                            ui.horizontal(|ui| {
                                deface_changed |= ui
                                    .checkbox(
                                        &mut self.deface_cfg.include_orbits,
                                        "Include orbits (eyes)",
                                    )
                                    .on_hover_text(
                                        "Also remove the orbital contents (the globes/eyes): the \
                                         flat face cut can leave them behind it. The region stays \
                                         in front of the brain, so it cannot reach the inferior \
                                         frontal lobes or temporal fossa, and brain and \
                                         cranial-vault bone are never removed",
                                    )
                                    .changed();
                            });
                            ui.horizontal(|ui| {
                                deface_changed |= ui
                                    .checkbox(
                                        &mut self.deface_cfg.include_ears,
                                        "Include ears",
                                    )
                                    .on_hover_text(
                                        "Also remove the ears (and temporal scalp at their \
                                         level): a flat face cut leaves the auricles, which are \
                                         a strong facial-recognition cue. The occiput/nape are \
                                         kept, and brain and cranial-vault bone are never removed",
                                    )
                                    .changed();
                            });
                            ui.horizontal(|ui| {
                                deface_changed |= ui
                                    .checkbox(
                                        &mut self.deface_cfg.include_zygoma,
                                        "Remove zygoma",
                                    )
                                    .on_hover_text(
                                        "Also remove the cheekbone (zygoma) and zygomatic arch, \
                                         extending into the lateral skull base behind them. The \
                                         flat cut sits in front of the brain, so these sit \
                                         behind it and survive; brain and CSF are never removed",
                                    )
                                    .changed();
                            });
                            ui.horizontal(|ui| {
                                deface_changed |= ui
                                    .checkbox(
                                        &mut self.deface_cfg.vertex_strip,
                                        "Strip vertex bone",
                                    )
                                    .on_hover_text(
                                        "Strip the skull cap and scalp toward the vertex, following \
                                         the brain surface per column. Brain/CSF are never removed",
                                    )
                                    .changed();
                            });
                        }
                        ui.horizontal(|ui| {
                            ui.label("Safety band:");
                            deface_changed |= ui
                                .add(
                                    egui::Slider::new(
                                        &mut self.deface_cfg.brain_protect_mm,
                                        0.0..=20.0,
                                    )
                                    .suffix(" mm")
                                    .clamping(egui::SliderClamping::Always),
                                )
                                .on_hover_text(
                                    "Hard band kept around the brain/vault; larger is safer and \
                                     removes slightly less face",
                                )
                                .changed();
                        });
                        if self.deface_cfg.region == diface_rs::MaskRegion::ExternalSoftTissue {
                            ui.horizontal(|ui| {
                                deface_changed |= ui
                                    .checkbox(
                                        &mut self.deface_cfg.deflesh_all,
                                        "Remove all external tissue (brain + vault only)",
                                    )
                                    .on_hover_text(
                                        "Remove all scalp, face, ears, neck and facial bone, \
                                         keeping only the intracranial contents and vault. \
                                         Uncheck to keep external tissue posterior of the brain \
                                         centre (back of the head/neck)",
                                    )
                                    .changed();
                            });
                            ui.horizontal(|ui| {
                                ui.label("Smooth deflesh edge:");
                                deface_changed |= ui
                                    .add(
                                        egui::Slider::new(
                                            &mut self.deface_cfg.deflesh_smooth_mm,
                                            0.0..=15.0,
                                        )
                                        .suffix(" mm")
                                        .clamping(egui::SliderClamping::Always),
                                    )
                                    .on_hover_text(
                                        "Feather the removal boundary: the defleshed surface \
                                         fades instead of ending in a hard cut. For anonymisation \
                                         keep 0 (the feather retains some original signal)",
                                    )
                                    .changed();
                            });
                        }
                    }
                }
                if deface_changed {
                    if let Some(shared) = &self.shared_deface {
                        if let Ok(mut g) = shared.lock() {
                            *g = self.deface_cfg.clone();
                        }
                    }
                }
                // Theme toggle
                if ui.checkbox(&mut self.theme_dark, "Dark theme (toggle light/dark)").changed() {
                    let theme_str = if self.theme_dark { "dark" } else { "light" };
                    if upload::save_theme(theme_str) {
                        self.last_msg = format!("Saved theme: {}", theme_str);
                    } else {
                        self.last_msg = "Failed to save theme".to_string();
                    }
                }

                ui.horizontal(|ui| {
                    ui.label("Parallel file operations:");
                    let mut anon_i = self.anon_threads as i32;
                    let resp = ui.add(egui::widgets::DragValue::new(&mut anon_i).range(1..= (num_cpus::get() as i32 * 2)).speed(1.0));
                    if resp.changed() {
                        self.anon_threads = anon_i.max(1) as usize;
                    }
                    ui.label("(will be saved when 'Save Settings' is clicked; restart required)");
                });
                ui.horizontal(|ui| {
                    ui.label("Upload request timeout (seconds):");
                    let mut timeout_i = self.request_timeout_secs as i64;
                    let resp = ui.add(
                        egui::widgets::DragValue::new(&mut timeout_i)
                            .range(5..=600)
                            .speed(1.0),
                    );
                    if resp.changed() {
                        self.request_timeout_secs = timeout_i.max(5) as u64;
                    }
                });
                if ui.button("Save Settings").clicked() {
                    let url = match self.base_url_mode {
                        0 => "https://www.penracourses.org.uk".to_string(),
                        1 => "http://localhost:8080".to_string(),
                        _ => self.custom_base_url.clone(),
                    };
                    let ok1 = upload::save_base_url(&url);
                    let ok2 = upload::save_skip_ssl(self.skip_ssl);
                    let ok3 = upload::save_parallelism(self.anon_threads);
                    let ok4 = upload::save_request_timeout_secs(self.request_timeout_secs);
                    if ok1 && ok2 && ok3 && ok4 {
                        self.last_msg = format!(
                            "Saved settings: {} (skip_ssl={}, parallelism={}, timeout={}s)",
                            url,
                            self.skip_ssl,
                            self.anon_threads,
                            self.request_timeout_secs
                        );
                    } else {
                        self.last_msg = "Failed to save settings".to_string();
                    }
                }
                ui.label(format!("Current base: {}", upload::base_site_url()));
                ui.horizontal(|ui| {
                    ui.label("Seed:");
                    let mut s = self.seed.clone().unwrap_or_default();
                    if ui.text_edit_singleline(&mut s).changed() {
                        let new_s = if s.is_empty() { None } else { Some(s.clone()) };
                        self.update_seed(new_s);
                    }
                });
                ui.horizontal(|ui| {
                    if ui.small_button("Show Logs").clicked() { self.log_window_open = !self.log_window_open; }
                    if ui.small_button("Refresh Logs").clicked() { self.last_msg = "Logs refreshed".to_string(); }
                    if ui.small_button("Clear Logs").clicked() {
                        let _ = std::fs::write(upload::log_file_path(), "");
                        self.last_msg = "Cleared logs".to_string();
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Log level:");
                    let mut current = self.log_level.clone();
                    egui::ComboBox::from_id_salt("log_level_combo").selected_text(&current).show_ui(ui, |ui| {
                        for &lvl in &["trace", "debug", "info", "warn", "error"] {
                            if ui.selectable_value(&mut current, lvl.to_string(), lvl).clicked() {
                                // selection handled below
                            }
                        }
                    });
                    if current != self.log_level {
                        self.log_level = current.clone();
                    }
                    if ui.small_button("Apply").clicked() {
                        match FILTER_RELOADER.get() {
                            Some(f) => {
                                let new_filter = EnvFilter::new(self.log_level.clone());
                                match f(new_filter) {
                                    Ok(_) => {
                                        if upload::save_log_level(&self.log_level) {
                                            self.last_msg = format!("Log level set to {}", self.log_level);
                                        } else {
                                            self.last_msg = format!("Log level set but failed to save: {}", self.log_level);
                                        }
                                    }
                                    Err(e) => self.last_msg = format!("Failed to set log level: {}", e),
                                }
                            }
                            None => {
                                self.last_msg = "Log reload handle not initialized".to_string();
                            }
                        }
                    }
                });
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(format!("Export dir: {}", self.export_dir.display()));
                if ui.small_button("Open").clicked() {
                    // Open folder using the platform default command (explorer / open / xdg-open)
                    let res = if cfg!(target_os = "windows") {
                        let p = self.export_dir.to_string_lossy().to_string().replace('/', "\\");
                        std::process::Command::new("explorer").arg(p).spawn()
                    } else if cfg!(target_os = "macos") {
                        std::process::Command::new("open").arg(self.export_dir.to_string_lossy().to_string()).spawn()
                    } else {
                        std::process::Command::new("xdg-open").arg(self.export_dir.to_string_lossy().to_string()).spawn()
                    };
                    match res {
                        Ok(_) => self.last_msg = format!("Opened {}", self.export_dir.display()),
                        Err(e) => self.last_msg = format!("Failed to open export dir: {}", e),
                    }
                }
            });
            });

            ui.separator();
            ui.label(format!("Last: {}", self.last_msg));
            ui.separator();
            if !self.processed.is_empty() {
                ui.collapsing("Processed items", |ui| {
                    egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                        for it in &self.processed {
                            ui.label(it);
                        }
                    });
                });
            }

            // Confirmation modal for Remove all
            if self.confirm_remove_all {
                egui::Window::new("Confirm remove all").collapsible(false).resizable(false).show(ui.ctx(), |ui| {
                    ui.label("This will permanently delete all anonymised files in the anon directory. This cannot be undone.");
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new("Yes, remove all").fill(egui::Color32::from_rgb(180,20,20))).clicked() {
                            let anon_dir = self.anon_dir();
                            let tx = match &self.tx { Some(t) => t.clone(), None => { let (t,_r)=mpsc::channel(); t } };
                            // immediately set UI state so progress bar appears before scan
                            let _ = tx.send("PROC:STEP:Removing files".to_string());
                            let _ = tx.send(format!("PROC:PROG:{}", 0.0));
                            thread::spawn(move || {
                                match upload::scan_for_upload_quick(&anon_dir, Some(tx.clone())) {
                                    Ok(series) => {
                                        let mut removed = 0usize;
                                        let total_files: usize = series.iter().map(|s| s.files.len()).sum();
                                        if total_files > 0 {
                                            let _ = tx.send("PROC:STEP:Removing files".to_string());
                                            let _ = tx.send(format!("PROC:PROG:{}", 0.0));
                                        }
                                        let mut processed_files = 0usize;
                                        // throttle remove-all progress updates to ~50 updates
                                        let remove_report_interval = std::cmp::max(1, total_files / 50);
                                        for s in &series {
                                            for f in &s.files {
                                                if std::fs::remove_file(&f.path).is_ok() {
                                                    upload::log_rpc_debug(&format!("Removed file: {}", f.path.display()));
                                                    removed += 1;
                                                } else {
                                                    upload::log_rpc_warn(&format!("Failed to remove file: {}", f.path.display()));
                                                }
                                                processed_files = processed_files.saturating_add(1);
                                                if total_files > 0 {
                                                    if (processed_files % remove_report_interval == 0) || (processed_files == total_files) {
                                                        let prog = (processed_files as f32 / total_files as f32).clamp(0.0, 1.0);
                                                        let _ = tx.send(format!("PROC:PROG:{}", prog));
                                                    }
                                                }
                                            }
                                        }
                                        // after removals, update in-memory cache and write an empty scan result
                                        let empty: Vec<SeriesInfo> = Vec::new();
                                        upload::store_last_scan(empty.clone());
                                        if let Ok(json2) = serde_json::to_string(&empty) {
                                            let _ = std::fs::write(".last_scan.json", &json2);
                                            let _ = tx.send("scan_written".to_string());
                                        }
                                        let _ = tx.send(format!("removed_all:{}", removed));
                                    }
                                    Err(e) => { let _ = tx.send(format!("Remove all failed: {}", e)); }
                                }
                                let _ = tx.send("done".to_string());
                            });
                            self.confirm_remove_all = false;
                        }
                        if ui.button("Cancel").clicked() {
                            self.confirm_remove_all = false;
                            self.last_msg = "Remove all cancelled".to_string();
                        }
                    });
                });
            }

            // Metadata single-view window
            if self.metadata_window_open {
                if let Some((title, map)) = &self.metadata_single {
                    egui::Window::new(format!("Metadata: {}", title)).open(&mut self.metadata_window_open).show(ui.ctx(), |ui| {
                        egui::ScrollArea::vertical().max_height(400.0).show(ui, |ui| {
                            for (k, v) in map {
                                ui.horizontal(|ui| { ui.label(format!("{}:", k)); ui.label(v); });
                            }
                        });
                    });
                }
            }

            // Logs window
            if self.log_window_open {
                let mut log_open = self.log_window_open;
                let mut do_refresh_logs = false;
                let mut do_clear_logs = false;
                egui::Window::new("Request/Response Logs").open(&mut log_open).show(ui.ctx(), |ui| {
                    let mut txt = self.log_cache.clone();
                    egui::ScrollArea::vertical().max_height(400.0).show(ui, |ui| {
                        ui.add(egui::TextEdit::multiline(&mut txt).desired_rows(20).desired_width(ui.available_width()));
                    });
                    ui.horizontal(|ui| {
                        if ui.button("Refresh").clicked() {
                            do_refresh_logs = true;
                        }
                        if ui.button("Clear").clicked() {
                            do_clear_logs = true;
                        }
                    });
                });
                self.log_window_open = log_open;
                if do_clear_logs {
                    let _ = std::fs::write(upload::log_file_path(), "");
                    self.refresh_log_cache(true);
                    self.last_msg = "Logs cleared".to_string();
                } else if do_refresh_logs {
                    self.refresh_log_cache(true);
                    self.last_msg = "Logs refreshed".to_string();
                }
            }

            // Metadata compare window (side-by-side)
            if self.metadata_compare_open {
                let mut compare_open = self.metadata_compare_open;
                egui::Window::new("Compare metadata").open(&mut compare_open).show(ui.ctx(), |ui| {
                    if self.metadata_compare.is_empty() {
                        ui.label("No files to compare");
                        return;
                    }
                    // build union of keys
                    let mut keys: Vec<String> = Vec::new();
                    let mut keyset: HashSet<String> = HashSet::new();
                    for (_name, map) in &self.metadata_compare {
                        for k in map.keys() {
                            if !keyset.contains(k) { keyset.insert(k.clone()); keys.push(k.clone()); }
                        }
                    }
                    // header row
                    ui.horizontal(|ui| {
                        ui.label("");
                        for (name, _map) in &self.metadata_compare {
                            ui.label(name);
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical().max_height(600.0).show(ui, |ui| {
                        for k in &keys {
                            ui.horizontal(|ui| {
                                ui.label(k);
                                // collect values for this key
                                let mut vals: Vec<Option<String>> = Vec::new();
                                for (_name, map) in &self.metadata_compare {
                                    vals.push(map.get(k).cloned());
                                }
                                // detect differences
                                let mut same = true;
                                let mut prev: Option<&String> = None;
                                for v in &vals {
                                    if let Some(s) = v {
                                        if let Some(pv) = prev { if pv != s { same = false; break; } } else { prev = Some(s); }
                                    } else {
                                        if prev.is_some() { same = false; break; }
                                    }
                                }
                                for v in vals {
                                    if same {
                                        ui.label(v.unwrap_or_default());
                                    } else {
                                        ui.colored_label(egui::Color32::YELLOW, v.unwrap_or_default());
                                    }
                                }
                            });
                            ui.separator();
                        }
                    });
                });
                self.metadata_compare_open = compare_open;
            }
            });
        });

        // About window rendered after central panel to ensure it's not hidden by layout
        if self.about_open {
            // load logo texture once when needed
            if self.logo_tex.is_none() {
                if let Ok(img) = image::load_from_memory(include_bytes!("../assets/generated/uploade-rs_logo_128.png")) {
                    let img = img.to_rgba8();
                    let size = [img.width() as usize, img.height() as usize];
                    let pixels: Vec<egui::Color32> = img
                        .chunks(4)
                        .map(|px| egui::Color32::from_rgba_unmultiplied(px[0], px[1], px[2], px[3]))
                        .collect();
                    let mut raw: Vec<u8> = Vec::with_capacity(pixels.len() * 4);
                    for c in &pixels {
                        raw.push(c.r()); raw.push(c.g()); raw.push(c.b()); raw.push(c.a());
                    }
                    let color_image = egui::ColorImage::from_rgba_unmultiplied(size, &raw);
                    let handle = ui.ctx().load_texture("about_logo", color_image, egui::TextureOptions::default());
                    self.logo_tex = Some(handle);
                } else {
                    tracing::warn!("Failed to load about logo image");
                }
            }

            let mut about_open = self.about_open;
            let mut do_refresh_logs = false;
            let mut do_clear_logs = false;
            egui::Window::new("About Uploader")
                .open(&mut about_open)
                .anchor(egui::Align2::RIGHT_TOP, egui::Vec2::new(-10.0, 40.0))
                .default_size(egui::vec2(600.0, 400.0))
                .resizable(true)
                .show(ui.ctx(), |ui| {
                    ui.horizontal(|ui| {
                        if let Some(tex) = &self.logo_tex {
                            let sz = egui::vec2(96.0, 96.0);
                            ui.image((tex.id(), sz));
                        }
                        ui.vertical(|ui| {
                            ui.heading("Uploader (Rust)");
                            ui.label(format!("Version: {}", env!("CARGO_PKG_VERSION")));
                            ui.label(format!("Base URL: {}", upload::base_site_url()));
                            ui.label(format!("Logged in: {}", self.logged_in_user.as_deref().unwrap_or("(not logged in)")));
                        });
                    });
                    ui.separator();
                    ui.label("Application logs:");
                    let mut txt = self.log_cache.clone();
                    egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                        ui.add(egui::TextEdit::multiline(&mut txt).desired_rows(10).desired_width(ui.available_width()));
                    });
                    ui.horizontal(|ui| {
                        if ui.button("Refresh").clicked() {
                            do_refresh_logs = true;
                        }
                        if ui.button("Clear").clicked() {
                            do_clear_logs = true;
                        }
                    });
                });
            self.about_open = about_open;
            if do_clear_logs {
                let _ = std::fs::write(upload::log_file_path(), "");
                self.refresh_log_cache(true);
                self.last_msg = "Logs cleared".to_string();
            } else if do_refresh_logs {
                self.refresh_log_cache(true);
                self.last_msg = "Logs refreshed".to_string();
            }
        }

        // Render toasts in a top-right area and drop expired ones.
        let now = Instant::now();
        self.toasts.retain(|(_m, exp)| *exp > now);
        if !self.toasts.is_empty() {
            egui::Area::new("toasts_area".into()).anchor(egui::Align2::RIGHT_TOP, egui::vec2(-10.0, 10.0)).show(ui.ctx(), |ui| {
                ui.vertical(|ui| {
                    for (msg, exp) in &self.toasts {
                        let remaining = exp.saturating_duration_since(now);
                        let _secs = remaining.as_secs_f32();
                        let label = format!("{}", msg);
                        // Draw a rounded colored frame with white text to make toasts stand out
                        egui::Frame::default()
                            .fill(egui::Color32::from_rgb(30, 144, 255)) // DodgerBlue background
                            .corner_radius(egui::CornerRadius::same(6))
                            .show(ui, |ui| {
                                ui.colored_label(egui::Color32::WHITE, label);
                            });
                        ui.add_space(6.0);
                    }
                });
            });
        }
    }
}

#[cfg(test)]
mod processing_workflow_tests;

// When built as a GUI-subsystem binary, a process launched from a terminal is
// not attached to that terminal's console, so its stdout/stderr vanish. Try to
// attach to the parent console so log output is visible when the user runs the
// program from a shell, while staying headless when launched by double-click.
#[cfg(windows)]
fn attach_parent_console() -> bool {
    use std::ffi::c_void;
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn GetConsoleWindow() -> *mut c_void;
    }
    unsafe {
        // Already have a console (e.g. a debug build launched from a shell).
        if !GetConsoleWindow().is_null() {
            return true;
        }
        AttachConsole(ATTACH_PARENT_PROCESS) != 0
    }
}

#[cfg(not(windows))]
fn attach_parent_console() -> bool {
    true
}

fn main() {
    // Attach to the invoking terminal (if any) before logging is configured so
    // that console output can be enabled below.
    use std::io::IsTerminal;
    let console_attached = attach_parent_console() && std::io::stderr().is_terminal();
    // Initialize structured logging (writes to ~/.uploader/request_log.txt).
    // Uses `RUST_LOG` env var for filter (defaults to info).
    let log_path = upload::log_file_path();
    let file = std::fs::OpenOptions::new().create(true).append(true).open(&log_path).unwrap_or_else(|e| {
        tracing::error!("Failed to open log file {}: {:?}", log_path.display(), e);
        std::process::exit(1);
    });
    let (non_blocking, guard) = tracing_appender::non_blocking(file);
    let env_filter = match EnvFilter::try_from_default_env() {
        Ok(f) => f,
        Err(_) => {
            if let Some(lvl) = upload::load_log_level() {
                EnvFilter::new(lvl)
            } else {
                EnvFilter::new("info")
            }
        }
    };
    let (filter_layer, handle) = reload::Layer::new(env_filter);
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking)
        .with_target(false);
    // Mirror logs to the terminal when the program was launched from one.
    let console_layer = if console_attached {
        Some(tracing_subscriber::fmt::layer().with_writer(std::io::stderr).with_target(false))
    } else {
        None
    };
    tracing_subscriber::registry()
        .with(filter_layer)
        .with(fmt_layer)
        .with(console_layer)
        .init();
    let reloader = Box::new(move |f: EnvFilter| -> Result<(), String> {
        handle.reload(f).map_err(|e| format!("{:?}", e))
    });
    let _ = FILTER_RELOADER.set(reloader);
    // keep guard alive for lifetime of program so logs flush correctly
    let _log_guard = guard;

    // Configure rayon threadpool for anonymization tasks. Priority order:
    // 1. `ANON_THREADS` env var
    // 2. saved config `parallelism` in ~/.uploader/config.json
    // 3. default to (num_cpus - 1) or 1.
    let threads = std::env::var("ANON_THREADS").ok().and_then(|s| s.parse::<usize>().ok())
        .or_else(|| upload::load_parallelism())
        .unwrap_or_else(|| {
            let n = num_cpus::get();
            if n > 1 { n.saturating_sub(1) } else { 1 }
        });
    if let Err(e) = rayon::ThreadPoolBuilder::new().num_threads(threads).build_global() {
        tracing::error!("Failed to configure global rayon thread pool: {:?}", e);
    }
    // if started with --meta-view, run the separate metadata viewer window and exit
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 && args[1] == "--meta-view" {
        let paths: Vec<String> = args.iter().skip(2).cloned().collect();
        run_meta_viewer(paths);
        return;
    }
    // if started with --anon, anonymize a single file and write to the given output path
    if args.len() >= 4 && args[1] == "--anon" {
        let in_path = std::path::Path::new(&args[2]);
        let out_path = std::path::Path::new(&args[3]);
        match anonymize_file(in_path, out_path.parent().unwrap_or_else(||std::path::Path::new(".")), false, false, false, None) {
            Ok(p) => {
                // if anonymizer wrote a file with same name under output dir, move/rename to requested path
                if p != out_path {
                    let _ = std::fs::rename(&p, out_path);
                }
                println!("OK:{}", out_path.display());
                std::process::exit(0);
            }
            Err(e) => {
                tracing::error!("ERROR:{}", e);
                std::process::exit(2);
            }
        }
    }
            // Pre-GUI: single-instance check using a per-user lockfile and a
            // local socket name. If another instance is running, connect to its
            // socket and send a short 'loaded' notification, then exit.
            let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| format!("pid{}", std::process::id()));
            let ipc_name = format!("uploader_rs_{}", user);
            let lock_path = runtime_ipc_dir().join(format!("uploader_rs_{}.lock", user));
            // open (and keep) the lock file for the lifetime of the process
            let mut lock_opts = std::fs::OpenOptions::new();
            lock_opts.create(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                lock_opts.mode(0o600);
            }
            let _lockfile = match lock_opts.open(&lock_path) {
                Ok(f) => {
                    if let Err(_) = f.try_lock_exclusive() {
                        // lock failed -> another instance likely running; notify it and exit
                        if let Ok(mut stream) = connect_ipc(ipc_name.as_str()) {
                            let _ = stream.write_all(b"loaded");
                        }
                        std::process::exit(0);
                    }
                    Some(f)
                }
                Err(e) => { tracing::error!("Failed to create lockfile {}: {:?}", lock_path.display(), e); std::process::exit(1); }
            };
    tracing::info!("Uploader (Rust) starting");
    let mut native_options = NativeOptions::default();
    // Keep wgpu for normal desktops, but use Glow for Citrix/RDP sessions
    // (where wgpu virtual adapters often lose their parent device) and allow
    // UPLOADER_RENDERER=glow|wgpu to override.
    let selected_renderer = select_renderer();
    native_options.renderer = selected_renderer;
    // Load window icon from embedded generated assets (if available)
    // Prefer a larger icon for taskbar/titlebar where supported.
    let icon_bytes: &[u8] = include_bytes!("../assets/generated/uploade-rs_icon_256.png");
    if let Ok(img) = image::load_from_memory(icon_bytes) {
        let rgba = img.to_rgba8();
        let (w, h) = (rgba.width(), rgba.height());
        native_options.viewport.icon = Some(std::sync::Arc::new(egui::IconData { rgba: rgba.into_raw(), width: w, height: h }));
    }
    // Set an explicit app id so desktop environments can match a .desktop file and show taskbar icons.
    native_options.viewport.app_id = Some("uploader_rs".to_string());

    // On Linux, install the user-local icon and .desktop file (best-effort).
    #[cfg(target_os = "linux")]
    {
        install::install_desktop_icon_and_file();
    }
    let run_result = eframe::run_native("Uploader (Rust)", native_options, Box::new(move |cc| {
        // create app and a channel for background notifications (NNG and tasks)
        let mut app = AppState::default();
        // register embedded image assets (generated by scripts/resize_assets.py)
        assets::register(cc);
        // ensure log file exists for debug output
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(upload::log_file_path());
        let (tx, rx) = mpsc::channel::<String>();
        app.rx = Some(rx);
        app.tx = Some(tx.clone());

        let shared_seed = Arc::new(std::sync::Mutex::new(app.seed.clone()));
        app.shared_seed = Some(shared_seed.clone());
        // Shared deface flag so the IPC (export "loaded") path uses the same
        // setting as the manual trigger.
        let shared_deface = Arc::new(std::sync::Mutex::new(app.deface_cfg.clone()));
        app.shared_deface = Some(shared_deface.clone());

        // Deferred token validation: run off the main thread with a short,
        // bounded timeout so a slow/unreachable server cannot block startup.
        // If a saved token exists, validate it and update the login UI state.
        if upload::has_api_token() {
            let tx_token = tx.clone();
            thread::spawn(move || {
                match upload::token_username_quick() {
                    Some(name) => {
                        let _ = tx_token.send(format!("LOGIN_USER:{}", name));
                    }
                    None => {
                        // Token file exists but validation failed / server unreachable.
                        // Leave the user logged out so they can (re)enter credentials.
                        let _ = tx_token.send("TOKEN_VALIDATION_FAILED".to_string());
                    }
                }
            });
        }

        // Spawn IPC listener thread to accept notifications from exporter app.
        // Binds to a per-user local socket and forwards received messages to the GUI via `tx`.
        let tx_clone = tx.clone();
        let export_dir_for_ipc = app.export_dir.clone();
        let shared_seed_for_ipc = shared_seed.clone();
        let shared_deface_for_ipc = shared_deface.clone();
        let ipc_name_clone = ipc_name.clone();
        thread::spawn(move || {
            use std::io::ErrorKind;
            // Attempt to bind; if address is in use, try to connect to see if another
            // process owns it. If connection fails, on Unix try removing a stale
            // socket file and retry bind once.
            match bind_ipc(ipc_name_clone.as_str()) {
                Ok(listener) => {
                    let _ = tx_clone.send(format!("IPC listener bound: {}", ipc_name_clone));
                    loop {
                        match listener.accept() {
                            Ok(mut conn) => {
                                let tx_conn = tx_clone.clone();
                                let export_conn = export_dir_for_ipc.clone();
                                let shared_seed_conn = shared_seed_for_ipc.clone();
                                let shared_deface_conn = shared_deface_for_ipc.clone();
                                thread::spawn(move || {
                                    let _ = conn.write_all(b"ok");
                                    let mut buf = [0u8; 512];
                                    let text = match conn.read(&mut buf) {
                                        Ok(n) if n > 0 => String::from_utf8_lossy(&buf[..n]).trim().to_string(),
                                        _ => String::new(),
                                    };
                                    if text == "loaded" {
                                        let current_seed = shared_seed_conn.lock().ok().and_then(|g| g.clone());
                                        let deface = shared_deface_conn.lock().map(|g| g.clone()).unwrap_or_default();
                                        enqueue_export_processing(export_conn, tx_conn.clone(), false, current_seed, deface);
                                        let _ = tx_conn.send("IPC:RECV:loaded (enqueued)".to_string());
                                    } else if !text.is_empty() {
                                        let _ = tx_conn.send(format!("IPC:RECV:{}", text));
                                    }
                                });
                            }
                            Err(e) => {
                                let _ = tx_clone.send(format!("IPC accept error: {:?}", e));
                                std::thread::sleep(std::time::Duration::from_millis(200));
                            }
                        }
                    }
                }
                Err(e) => {
                    if e.kind() == ErrorKind::AddrInUse {
                        // Someone is bound to this name. Try connecting — if connect
                        // succeeds, another live process owns it; otherwise, we may
                        // have a stale socket file to clean up (Unix).
                        match connect_ipc(ipc_name_clone.as_str()) {
                            Ok(_) => {
                                let _ = tx_clone.send(format!("IPC listener already running: {}", ipc_name_clone));
                            }
                            Err(_) => {
                                // Attempt cleanup on Unix and retry bind once
                                #[cfg(unix)]
                                {
                                    let path = local_socket_path(&ipc_name_clone);
                                    if path.exists() {
                                        let _ = std::fs::remove_file(path);
                                    }
                                }
                                match bind_ipc(ipc_name_clone.as_str()) {
                                    Ok(listener) => {
                                        let _ = tx_clone.send(format!("IPC listener rebound after cleanup: {}", ipc_name_clone));
                                        loop {
                                            match listener.accept() {
                                                Ok(mut conn) => {
                                                    let tx_conn = tx_clone.clone();
                                                    let export_conn = export_dir_for_ipc.clone();
                                                    let shared_seed_conn = shared_seed_for_ipc.clone();
                                                    let shared_deface_conn = shared_deface_for_ipc.clone();
                                                    thread::spawn(move || {
                                                        let _ = conn.write_all(b"ok");
                                                        let mut buf = [0u8; 512];
                                                        let text = match conn.read(&mut buf) {
                                                            Ok(n) if n > 0 => String::from_utf8_lossy(&buf[..n]).trim().to_string(),
                                                            _ => String::new(),
                                                        };
                                                        if text == "loaded" {
                                                            let current_seed = shared_seed_conn.lock().ok().and_then(|g| g.clone());
                                                            let deface = shared_deface_conn.lock().map(|g| g.clone()).unwrap_or_default();
                                                            enqueue_export_processing(export_conn, tx_conn.clone(), false, current_seed, deface);
                                                            let _ = tx_conn.send("IPC:RECV:loaded (enqueued)".to_string());
                                                        } else if !text.is_empty() {
                                                            let _ = tx_conn.send(format!("IPC:RECV:{}", text));
                                                        }
                                                    });
                                                }
                                                Err(e) => {
                                                    let _ = tx_clone.send(format!("IPC accept error: {:?}", e));
                                                    std::thread::sleep(std::time::Duration::from_millis(200));
                                                }
                                            }
                                        }
                                    }
                                    Err(e2) => {
                                        let _ = tx_clone.send(format!("IPC bind failed after cleanup: {:?}", e2));
                                    }
                                }
                            }
                        }
                    } else {
                        let _ = tx_clone.send(format!("IPC bind failed: {:?}", e));
                    }
                }
            }
        });

        let anon_dir = app.anon_dir();
        app.ready_series = Vec::new();
        app.selected_series = Vec::new();
        app.last_msg = format!("Ready to scan: {}", anon_dir.display());

        // Process any outstanding exported DICOMs. The processing worker performs a
        // fresh scan at the end of each run (and READY_FILES mutations are serialized
        // against the scan's cache rebuild), so the ready list is populated correctly
        // after anonymization completes.
        //
        // When there is nothing outstanding to anonymize, skip the export move and
        // scan immediately instead, keeping startup responsive and avoiding needless
        // directory churn on every launch.
        let tx_scan = tx.clone();
        if export_has_files(&app.export_dir) {
            app.trigger_process_export();
        } else if let Err(e) = request_scan(&anon_dir, Some(tx_scan.clone())) {
            let _ = tx_scan.send(format!("Initial ready refresh request failed: {}", e));
        }

        Ok(Box::new(app))
    }));

    match run_result {
        Ok(()) => {}
        Err(err) => {
            tracing::error!("eframe failed with {:?}: {}", selected_renderer, err);
            let explicitly_set = std::env::var_os("UPLOADER_RENDERER").is_some();
            if selected_renderer == eframe::Renderer::Wgpu && !explicitly_set {
                tracing::warn!("Retrying the uploader with the Glow renderer");
                // Release the single-instance lock before starting the fallback
                // process; the new process will take it over.
                drop(_lockfile);
                match std::env::current_exe() {
                    Ok(exe) => {
                        let mut cmd = std::process::Command::new(exe);
                        cmd.args(std::env::args_os().skip(1));
                        cmd.env("UPLOADER_RENDERER", "glow");
                        match cmd.spawn() {
                            Ok(_) => std::process::exit(0),
                            Err(e) => tracing::error!("Failed to restart with Glow: {}", e),
                        }
                    }
                    Err(e) => tracing::error!("Failed to locate current executable: {}", e),
                }
            }
        }
    }

    tracing::info!("Uploader (Rust) shutting down");
}
