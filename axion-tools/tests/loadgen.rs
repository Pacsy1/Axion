//! Focused end-to-end tests: short synthetic-client runs against an embedded server.
//!
//! These exercise the same [`axion_tools::loadgen::run`] path as the binary,
//! with fewer clients and shorter traffic windows than the 50-client/60-second
//! acceptance profile. One run uses the plain offline handshake and the other
//! uses encrypted + compressed login. A third test drives the bounded two-client
//! tab-list join/leave verification. No external process or interpreted tooling
//! is needed.

use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axion_core::observability::LogLevel;
use axion_core::{LifecycleState, Server, ServerConfig, SharedState};
use axion_protocol::offline_uuid;
use axion_tools::loadgen::{
    self, LoadConfig, LoadReport, PEER_MOVE_DEADLINE, PEER_MOVE_OFFSET, PLAYER_REMOVE_DEADLINE,
    TAB_VERIFY_DEADLINE,
};

fn free_port() -> (u16, TcpListener) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("could not reserve loopback port");
    let port = listener.local_addr().expect("no local address").port();
    (port, listener)
}

/// Server config `data-root` must be relative, so keep the temporary data
/// directory under the test's current directory and remove it afterwards.
fn temp_root(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock went backwards")
        .as_nanos();
    PathBuf::from(format!(
        "axion-loadgen-test-{label}-{}-{nonce}",
        std::process::id()
    ))
}

/// Runs an embedded server on the test thread and a synthetic-client workload
/// on a named thread, returning the workload's result and the data root.
fn run_embedded<T, F>(
    mut config: LoadConfig,
    encryption: bool,
    scrape_metrics: bool,
    work: F,
) -> (Result<T, String>, PathBuf)
where
    T: Send + 'static,
    F: FnOnce(LoadConfig) -> Result<T, String> + Send + 'static,
{
    let (port, port_guard) = free_port();
    let (metrics_port, metrics_guard) = free_port();
    let root = temp_root(if encryption { "encrypted" } else { "plain" });
    fs::create_dir_all(root.join("plugins")).expect("could not create plugins directory");

    let mut server_config = ServerConfig {
        data_root: root.clone(),
        port,
        max_players: 16,
        max_connections_per_ip: 16,
        connection_rate_per_ip: 64,
        login_max_attempts: 64,
        login_max_failures: 64,
        metrics_port,
        autosave_ticks: 0,
        save_on_stop: false,
        spawn_chunk_radius: 0,
        encryption,
        compression_threshold: 256,
        log_level: LogLevel::Warn,
        audit_log: false,
        ..ServerConfig::default()
    };
    server_config.bind = "127.0.0.1".parse().expect("valid loopback address");
    let mut server = Server::new(server_config);
    // `Server` owns raw plugin handles and is not `Send`: it must run on the
    // test thread. The load generator runs on its own thread and waits for the
    // server to become ready.
    let shared = server.shared().clone();
    drop(port_guard);
    drop(metrics_guard);

    config.port = port;
    config.server_metrics_port = if scrape_metrics { metrics_port } else { 0 };
    let stop_shared = shared.clone();
    let runner = thread::Builder::new()
        .name("axion-loadgen-test-runner".to_owned())
        .spawn(move || {
            struct StopOnDrop(Arc<SharedState>);
            impl Drop for StopOnDrop {
                fn drop(&mut self) {
                    self.0.stop();
                }
            }
            let _stop = StopOnDrop(stop_shared);
            let deadline = Instant::now() + Duration::from_secs(5);
            while shared.lifecycle_state() != LifecycleState::Running {
                if Instant::now() >= deadline {
                    panic!("server did not reach Running state");
                }
                thread::sleep(Duration::from_millis(10));
            }
            work(config)
        })
        .expect("could not start loadgen thread");

    server.run().expect("server run failed");
    let report = runner.join().expect("loadgen thread panicked");
    (report, root)
}

#[test]
fn short_run_completes_login_traffic_and_metrics() {
    let mut config = LoadConfig::default();
    config.clients = 3;
    config.ramp_clients_per_second = 6;
    config.duration_seconds = 2;
    config.chat_interval_ms = 250;
    config.movement_interval_ms = 200;
    config.username_prefix = "LoadTest".to_owned();
    config.report_dir = PathBuf::from("loadgen/results/test");
    let (result, root) = run_embedded(config, false, true, |config| loadgen::run(&config));
    let report: LoadReport = result.expect("load run failed");

    assert!(report.is_success(), "unexpected report: {report:?}");
    assert_eq!(report.connect_attempts, 3);
    assert_eq!(report.connects, 3);
    assert_eq!(report.logins, 3);
    assert_eq!(report.completed, 3);
    assert_eq!(report.unexpected_disconnects, 0);
    assert!(report.disconnect_reasons.is_empty());
    assert!(report.ticks > 0);
    assert!(report.chat_messages > 0);
    assert!(report.movements > 0);
    assert!(report.packets_out > 0 && report.bytes_out > 0);
    assert!(report.server_tick_first.is_some() && report.server_tick_last.is_some());
    let metrics = report
        .server_metrics
        .as_deref()
        .expect("server metrics were not scraped");
    assert!(
        metrics.contains("axion_tick"),
        "metrics snapshot: {metrics}"
    );
    // The endpoint publishes a snapshot every 100 ticks, so a 2-second run may
    // still see the initial zeroed text; verify the §10 schema, not its values.
    assert!(
        metrics.contains("axion_connections_accepted_total"),
        "metrics snapshot: {metrics}"
    );
    assert!(
        metrics.contains("axion_bytes_in_total"),
        "metrics snapshot: {metrics}"
    );

    let paths = report
        .write(&root.join("report.txt"))
        .expect("report write failed");
    assert_eq!(paths.len(), 2);
    assert!(paths.iter().all(|path| path.is_file()));
    let text = fs::read_to_string(&paths[0]).expect("could not read text report");
    assert!(text.contains("result=PASS"));
    assert!(text.contains("axion_loadgen_connects_total 3"));
    let json = fs::read_to_string(&paths[1]).expect("could not read JSON report");
    assert!(json.contains("\"server_metrics_error\":null"));

    fs::remove_dir_all(&root).expect("could not remove temporary directory");
}

#[test]
fn encrypted_and_compressed_run_completes() {
    let mut config = LoadConfig::default();
    config.encryption = true;
    config.clients = 1;
    config.ramp_clients_per_second = 1;
    config.duration_seconds = 1;
    config.chat_interval_ms = 200;
    config.movement_interval_ms = 200;
    config.username_prefix = "LoadCrypt".to_owned();
    config.report_dir = PathBuf::from("loadgen/results/test-encrypted");
    let (result, root) = run_embedded(config, true, false, |config| loadgen::run(&config));
    let report: LoadReport = result.expect("encrypted load run failed");

    assert!(
        report.is_success(),
        "unexpected encrypted report: {report:?}"
    );
    assert!(report.config.encryption);
    assert_eq!(report.connect_attempts, 1);
    assert_eq!(report.connect_failures, 0);
    assert_eq!(report.connects, 1);
    assert_eq!(report.logins, 1);
    assert_eq!(report.completed, 1);
    assert_eq!(report.unexpected_disconnects, 0);
    assert!(report.disconnect_reasons.is_empty());
    assert!(report.chat_messages > 0 && report.movements > 0);
    assert!(report.packets_in > 0 && report.bytes_in > 0);
    assert!(report.packets_out > 0 && report.bytes_out > 0);
    assert!(report.server_metrics.is_none());
    assert!(report.server_metrics_error.is_none());

    fs::remove_dir_all(&root).expect("could not remove temporary directory");
}

#[test]
fn two_clients_see_each_other_move_and_leave_removes_the_tab_entry() {
    let mut config = LoadConfig::default();
    config.clients = 2;
    config.ramp_clients_per_second = 2;
    config.duration_seconds = 1;
    config.username_prefix = "LoadPair".to_owned();
    config.report_dir = PathBuf::from("loadgen/results/test-two-clients");
    assert!(
        !config.encryption,
        "peer-position check uses the offline wire"
    );
    let first_name = config.username(0);
    let second_name = config.username(1);
    let first_uuid = offline_uuid(&first_name);
    let second_uuid = offline_uuid(&second_name);

    let (result, root) = run_embedded(config, false, false, |config| {
        loadgen::verify_two_client_tab_list(&config)
    });
    let verification = result.expect("two-client verification failed");

    for tab in [
        &verification.first_client_tab,
        &verification.second_client_tab,
    ] {
        assert_eq!(tab.len(), 2, "tab list has unexpected entries: {tab:?}");
        assert_eq!(
            tab.get(&first_uuid).map(String::as_str),
            Some(first_name.as_str())
        );
        assert_eq!(
            tab.get(&second_uuid).map(String::as_str),
            Some(second_name.as_str())
        );
    }

    // Entity ids come from each client's own play login; the broadcast seen by
    // client 0 must carry client 1's id, not client 0's.
    assert!(verification.first_entity_id > 0);
    assert!(verification.second_entity_id > 0);
    assert_ne!(verification.first_entity_id, verification.second_entity_id);
    assert_eq!(
        verification.movement.sender_entity_id,
        verification.second_entity_id
    );
    assert_eq!(
        verification.movement.observed_entity_id,
        verification.second_entity_id
    );
    assert_eq!(verification.movement.uuid, second_uuid);
    // Client 1 sends serverbound 0x1e at spawn + 0.25 x; client 0 must decode
    // exactly that position from clientbound 0x23.
    let moved_to = (0.5 + PEER_MOVE_OFFSET, 64.0, 0.5);
    assert_eq!(verification.movement.sent_position, moved_to);
    assert_eq!(verification.movement.observed_position, moved_to);
    assert_eq!(PEER_MOVE_OFFSET, 0.25);
    assert!(
        verification.movement.latency < PEER_MOVE_DEADLINE,
        "peer movement took {:?}",
        verification.movement.latency
    );
    // Ten server ticks rather than one: the broadcast is normally immediate,
    // but a busy test host must not make the timing assertion flaky.
    assert!(
        verification.movement.latency <= Duration::from_millis(500),
        "peer movement was not prompt: {:?}",
        verification.movement.latency
    );

    assert_eq!(verification.removed_uuid, second_uuid);
    assert!(
        verification.remove_latency < PLAYER_REMOVE_DEADLINE,
        "player_remove took {:?}",
        verification.remove_latency
    );
    // Ten server ticks rather than one: the broadcast is normally immediate,
    // but a busy test host must not make the timing assertion flaky.
    assert!(
        verification.remove_latency <= Duration::from_millis(500),
        "player_remove was not prompt: {:?}",
        verification.remove_latency
    );
    assert!(PLAYER_REMOVE_DEADLINE < TAB_VERIFY_DEADLINE);
    assert!(PEER_MOVE_DEADLINE < TAB_VERIFY_DEADLINE);

    fs::remove_dir_all(&root).expect("could not remove temporary directory");
}
