mod analysis;
mod cases;
mod commands;
mod common;
mod db;
mod downloads;
mod exports;
mod library;
mod models;
mod search;
mod sources;
mod storage;
mod updates;
mod vault;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use crate::commands::*;
use crate::downloads::DownloadPartWriter;
use analysis::AnalysisManager;
use library::LibraryManager;
use tauri::utils::config::BackgroundThrottlingPolicy;
use tauri::Manager;

#[cfg(target_os = "windows")]
fn configure_bundled_native_runtime<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> anyhow::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::SetDllDirectoryW;

    let runtime_dir = app.path().resource_dir()?.join("assets/native_runtime");
    if runtime_dir.is_dir() {
        // ONNX Runtime loads provider DLLs (and CUDA's secondary DLLs) on demand. Restrict
        // that search to the signed installer payload before any model is initialized.
        let mut wide = runtime_dir.as_os_str().encode_wide().collect::<Vec<_>>();
        wide.push(0);
        unsafe { SetDllDirectoryW(PCWSTR(wide.as_ptr()))? };

        let existing = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![runtime_dir.clone()];
        paths.extend(std::env::split_paths(&existing));
        std::env::set_var("PATH", std::env::join_paths(paths)?);
    }

    if std::env::var_os("PURSUE_PDFIUM_PATH").is_none() {
        let pdfium_dir = app.path().resource_dir()?.join("assets/pdfium");
        if pdfium_dir.is_dir() {
            std::env::set_var("PURSUE_PDFIUM_PATH", pdfium_dir);
        }
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn configure_bundled_native_runtime<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> anyhow::Result<()> {
    if std::env::var_os("PURSUE_PDFIUM_PATH").is_none() {
        let pdfium_dir = app.path().resource_dir()?.join("assets/pdfium");
        if pdfium_dir.is_dir() {
            std::env::set_var("PURSUE_PDFIUM_PATH", pdfium_dir);
        }
    }
    Ok(())
}

pub struct AppState {
    pub db: sqlx::SqlitePool,
    pub library: Arc<LibraryManager>,
    pub analysis: Arc<AnalysisManager>,
    // Separate semaphores: a burst of DVIDS metadata resolutions (fast, small requests) and
    // actual file downloads (slow, high-throughput) both drive the same hidden webview, but
    // previously shared one 4-permit semaphore, letting a resolution burst starve real
    // downloads (or vice versa).
    pub webview_semaphore: Arc<tokio::sync::Semaphore>,
    pub dvids_semaphore: Arc<tokio::sync::Semaphore>,
    pub download_writers: Arc<tokio::sync::Mutex<HashMap<String, DownloadPartWriter>>>,
    pub download_progress_writes: Arc<tokio::sync::Mutex<HashMap<String, DownloadProgressWrite>>>,
    // Item ids with a webview download pump currently running. A second pump for the same
    // item (e.g. a caller that timed out and re-invoked while the first is still streaming)
    // would append to the same part file concurrently and corrupt offsets.
    pub active_webview_pumps: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

#[derive(Debug, Clone, Copy)]
pub struct DownloadProgressWrite {
    pub offset: u64,
    pub at: Instant,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_sql::Builder::default().build())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(
            tauri_plugin_log::Builder::default()
                .targets([
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
                        file_name: Some("pursue".into()),
                    }),
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Webview),
                ])
                .level(log::LevelFilter::Info)
                .build(),
        )
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let handle = app.handle().clone();
            configure_bundled_native_runtime(&handle)?;

            // Create a hidden WAR.gov-origin webview for same-origin source access.
            let _ = tauri::WebviewWindowBuilder::new(
                &handle,
                "war-gov-resolver",
                tauri::WebviewUrl::External("https://www.war.gov/UFO/".parse().unwrap()),
            )
            .background_throttling(BackgroundThrottlingPolicy::Disabled)
            .visible(false)
            .build();

            tauri::async_runtime::block_on(async move {
                let pool = db::init_db(&handle).await?;

                let library = Arc::new(LibraryManager::new(&handle)?);
                let analysis = Arc::new(AnalysisManager::new(pool.clone(), library.clone()));

                library.init().await?;

                // Initialize search engine with correct models path
                crate::search::init_search_engine(library.app_data_dir().join("models"));

                handle.manage(AppState {
                    db: pool,
                    library,
                    analysis,
                    webview_semaphore: Arc::new(tokio::sync::Semaphore::new(4)), // Avoid deadlock with concurrency
                    dvids_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
                    download_writers: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
                    download_progress_writes: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
                    active_webview_pumps: Arc::new(std::sync::Mutex::new(
                        std::collections::HashSet::new(),
                    )),
                });
                anyhow::Ok(())
            })?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            sync_official_source_with_csv,
            repair_official_source_records,
            get_latest_sync_diffs,
            list_records,
            list_records_page,
            get_record,
            get_database_status,
            get_record_artifact_path,
            update_download_item_status,
            download_missing_records,
            queue_record_download,
            get_bulk_download_status,
            get_download_job_window,
            get_next_download_items,
            begin_download_item,
            append_download_chunk,
            finalize_download_item,
            download_war_gov_item_with_webview,
            fail_download_item,
            reset_download_item_part,
            cancel_bulk_download,
            resolve_dvids_metadata,
            import_manual_file,
            ingest_web_page,
            analyze_record,
            get_analysis_result,
            search,
            list_cases,
            create_case,
            update_case_notes,
            add_record_to_case,
            export_case,
            get_hardware_diagnostics,
            get_disk_space_info,
            get_update_target,
            prepare_for_update,
            check_app_update,
            download_app_update,
            install_unsigned_update,
            begin_hugging_face_device_auth,
            complete_hugging_face_device_auth,
            set_hugging_face_manual_token,
            provision_model,
            check_model_status,
            get_system_stats,
            analyze_all_records,
            index_all_records,
            get_record_chunks,
            get_model_registry,
            verify_vault_integrity,
            get_vault_encryption_status,
            clear_evidence_cache,
            get_latest_download_job,
            get_app_settings,
            set_app_settings,
            cleanup_duplicates,
            cleanup_poisoned_artifacts,
            factory_reset,
            get_forensic_report,
            get_intelligence_logs,
            index_record,
            synthesize_intelligence,
            synthesize_all_records,
            reprocess_all_records,
            abort_analysis,
            check_neural_runtime_status,
            provision_neural_runtime,
            get_log_path,
            open_logs_directory,
            get_storage_location,
            set_storage_location
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
