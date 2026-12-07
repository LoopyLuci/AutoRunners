mod commands;

pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            commands::daemon_ping,
            commands::get_status,
            commands::get_telemetry,
            commands::get_config,
            commands::get_interfaces,
            commands::get_events,
            commands::get_jobs,
            commands::get_github_runners,
            commands::get_logs,
            commands::run_op,
        ])
        .run(tauri::generate_context!())
        .expect("error while running AutoRunners");
}
