//! Superviseur avec le faux llama-server.

mod common;

use std::time::Duration;

use enginex_engine::supervisor::{EngineState, LaunchSpec, Supervisor, SupervisorConfig};

fn sup(dir: &std::path::Path, port: u16, timeout: Duration) -> Supervisor {
    Supervisor::new(SupervisorConfig {
        port,
        log_path: dir.join("logs/llama-server.log"),
        nvidia_smi: "/nonexistent".into(),
        ready_timeout: timeout,
        load_limit: timeout * 20,
    })
}

fn spec(bin: std::path::PathBuf, port: u16) -> LaunchSpec {
    LaunchSpec {
        isolated_dir: None,
        bin,
        argv: vec![
            "-m".into(),
            "m.gguf".into(),
            "--port".into(),
            port.to_string(),
            "-c".into(),
            "4096".into(),
        ],
        model_bytes: 1 << 30,
        preset_id: 7,
        env: Vec::new(),
        fallback_argv: None,
    }
}

async fn until(s: &Supervisor, f: impl Fn(&EngineState) -> bool) -> EngineState {
    let mut rx = s.subscribe();
    let r = tokio::time::timeout(Duration::from_secs(10), rx.wait_for(|st| f(st))).await;
    r.expect("délai").expect("canal").clone()
}

#[tokio::test]
async fn starts_becomes_ready_and_stops() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let s = sup(dir.path(), port, Duration::from_secs(10));
    s.start(spec(common::fake_bin(), port)).await.unwrap();
    assert!(matches!(s.state(), EngineState::Starting { preset_id: 7, .. }));
    let st = until(&s, |st| matches!(st, EngineState::Ready { .. })).await;
    let EngineState::Ready { pid, .. } = st else {
        unreachable!()
    };
    assert!(s.logs(50).iter().any(|l| l.contains("server is listening")));
    assert!(
        std::fs::read_to_string(dir.path().join("logs/llama-server.log"))
            .unwrap()
            .contains("argv")
    );
    let client = reqwest::Client::new();
    let props = enginex_engine::probe::props(&client, port).await.unwrap();
    assert_eq!(
        props
            .pointer("/default_generation_settings/n_ctx")
            .and_then(|v| v.as_u64()),
        Some(4096)
    );
    assert!(enginex_engine::probe::tools_probe(&client, port).await.unwrap());
    let t = std::time::Instant::now();
    s.stop(false).await;
    assert!(t.elapsed() < Duration::from_secs(15));
    assert_eq!(s.state(), EngineState::Stopped);
    // Le processus n'existe plus.
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}/status")).exists() || {
            std::fs::read_to_string(format!("/proc/{pid}/status"))
                .unwrap()
                .contains("zombie")
        }
    );
}

#[tokio::test]
async fn oom_gives_cause_without_restart() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let s = sup(dir.path(), port, Duration::from_secs(10));
    let bin = common::wrapper(&dir.path().join("oom"), "FAKE_OOM=1");
    s.start(spec(bin, port)).await.unwrap();
    let st = until(&s, |st| matches!(st, EngineState::Failed { .. })).await;
    let EngineState::Failed {
        cause,
        last_lines,
        preset_id,
    } = st
    else {
        unreachable!()
    };
    assert_eq!((cause.as_str(), preset_id), ("VRAM insuffisante", 7));
    assert!(last_lines.iter().any(|l| l.contains("cudaMalloc")));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(matches!(s.state(), EngineState::Failed { .. }), "pas de relance");
}

#[tokio::test]
async fn crash_after_ready() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let s = sup(dir.path(), port, Duration::from_secs(10));
    let bin = common::wrapper(&dir.path().join("crash"), "FAKE_LOAD_MS=0 FAKE_CRASH_MS=1500");
    s.start(spec(bin, port)).await.unwrap();
    until(&s, |st| matches!(st, EngineState::Ready { .. })).await;
    let st = until(&s, |st| matches!(st, EngineState::Failed { .. })).await;
    let EngineState::Failed { cause, .. } = st else {
        unreachable!()
    };
    assert!(cause.contains("segmentation"), "{cause}");
}

#[tokio::test]
async fn load_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let s = sup(dir.path(), port, Duration::from_millis(800));
    let bin = common::wrapper(&dir.path().join("slow"), "FAKE_LOAD_MS=60000");
    s.start(spec(bin, port)).await.unwrap();
    let st = until(&s, |st| matches!(st, EngineState::Failed { .. })).await;
    let EngineState::Failed { cause, .. } = st else {
        unreachable!()
    };
    assert_eq!(cause, "délai de chargement dépassé");
}

#[tokio::test]
async fn load_that_progresses_outlives_the_stall_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    // Silence toléré 800 ms ; chargement de 2,5 s qui écrit toutes les 200 ms.
    let s = sup(dir.path(), port, Duration::from_millis(800));
    let bin = common::wrapper(&dir.path().join("ticking"), "FAKE_LOAD_MS=2500 FAKE_LOAD_TICK_MS=200");
    s.start(spec(bin, port)).await.unwrap();
    let st = until(&s, |st| {
        matches!(st, EngineState::Ready { .. } | EngineState::Failed { .. })
    })
    .await;
    assert!(matches!(st, EngineState::Ready { .. }), "{st:?}");
    s.stop(false).await;
}

#[tokio::test]
async fn restart_replaces_previous() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let s = sup(dir.path(), port, Duration::from_secs(10));
    s.start(spec(common::fake_bin(), port)).await.unwrap();
    until(&s, |st| matches!(st, EngineState::Ready { .. })).await;
    let mut sp = spec(common::fake_bin(), port);
    sp.preset_id = 8;
    s.start(sp).await.unwrap();
    let st = until(&s, |st| matches!(st, EngineState::Ready { preset_id: 8, .. })).await;
    assert_eq!(st.preset_id(), Some(8));
    s.stop(false).await;
}

/// Un plantage des heures après le chargement n'est pas un refus du
/// décodage spéculatif : pas de relance silencieuse « sans ».
#[tokio::test]
async fn crash_after_ready_does_not_fall_back() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let s = sup(dir.path(), port, Duration::from_secs(10));
    let bin = common::wrapper(&dir.path().join("crash-spec"), "FAKE_LOAD_MS=0 FAKE_CRASH_MS=1500");
    let mut sp = spec(bin, port);
    sp.fallback_argv = Some(sp.argv.clone());
    s.start(sp).await.unwrap();
    until(&s, |st| matches!(st, EngineState::Ready { .. })).await;
    until(&s, |st| matches!(st, EngineState::Failed { .. })).await;
    assert_eq!(s.fell_back(), None);
}

/// Une ligne de journal non UTF-8 n'arrête pas la lecture des suivantes.
#[tokio::test]
async fn non_utf8_log_lines_do_not_stop_the_pump() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let s = sup(dir.path(), port, Duration::from_secs(10));
    let tmp = dir.path().join("bavard.tmp");
    let bin = dir.path().join("bavard");
    std::fs::write(
        &tmp,
        "#!/bin/sh\nprintf 'avant\\n\\377\\376 octets\\napres\\n'\nexec sleep 5\n",
    )
    .unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&tmp, &bin).unwrap();
    s.start(spec(bin, port)).await.unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let logs = s.logs(50);
        if logs.iter().any(|l| l == "apres") {
            assert!(logs.iter().any(|l| l.ends_with(" octets")), "{logs:?}");
            break;
        }
        assert!(std::time::Instant::now() < end, "ligne d'après jamais lue : {logs:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    s.stop(false).await;
}

#[tokio::test]
async fn waits_for_previous_listener_before_launch() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let previous = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let s = sup(dir.path(), port, Duration::from_secs(10));
    let launch = s.start(spec(common::fake_bin(), port));
    tokio::pin!(launch);
    assert!(
        tokio::time::timeout(Duration::from_millis(350), &mut launch)
            .await
            .is_err()
    );
    assert_eq!(s.state(), EngineState::Stopped);
    drop(previous);
    launch.await.unwrap();
    until(&s, |st| matches!(st, EngineState::Ready { .. })).await;
    assert!(s.stop(false).await);
}

/// Deux fausses cartes dont l'occupation se lit dans un fichier.
fn cards(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let (smi, used) = (dir.join("nvidia-smi"), dir.join("used"));
    std::fs::write(&used, "4").unwrap();
    let script = format!(
        "#!/bin/sh\nu=$(cat {})\necho \"0, RTX 5060 Ti, 16311, $u, 40, 620.70\"\necho \"1, RTX 3060, 12288, $u, 40, 620.70\"\n",
        used.display()
    );
    std::fs::write(&smi, script).unwrap();
    std::fs::set_permissions(&smi, std::fs::Permissions::from_mode(0o755)).unwrap();
    (smi, used)
}

#[tokio::test]
async fn the_next_engine_waits_until_the_cards_are_free_again() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let (smi, used) = cards(dir.path());
    let s = Supervisor::new(SupervisorConfig {
        nvidia_smi: smi,
        port,
        log_path: dir.path().join("log"),
        ready_timeout: Duration::from_secs(10),
        load_limit: Duration::from_secs(60),
    });
    s.start(spec(common::fake_bin(), port)).await.unwrap();
    until(&s, |st| matches!(st, EngineState::Ready { .. })).await;
    // Le pilote rend la mémoire bien après la sortie du processus.
    std::fs::write(&used, "9000").unwrap();
    let file = used.clone();
    let released = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        std::fs::write(&file, "120").unwrap();
        std::time::Instant::now()
    });
    s.start(spec(common::fake_bin(), port)).await.unwrap();
    let started = std::time::Instant::now();
    assert!(
        started >= released.await.unwrap(),
        "relancé sur des cartes encore pleines"
    );
    until(&s, |st| matches!(st, EngineState::Ready { .. })).await;

    // Un autre programme a pris la place entre-temps : l'attente reste bornée.
    std::fs::write(&used, "3000").unwrap();
    let t = std::time::Instant::now();
    s.start(spec(common::fake_bin(), port)).await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(9), "{:?}", t.elapsed());
    assert!(s.stop(false).await);
}

#[tokio::test]
async fn stop_during_port_wait_prevents_restart() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let previous = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let s = sup(dir.path(), port, Duration::from_secs(10));
    let launch = s.start(spec(common::fake_bin(), port));
    tokio::pin!(launch);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut launch)
            .await
            .is_err()
    );
    assert!(s.stop(false).await);
    drop(previous);
    assert!(launch.await.is_err());
    assert_eq!(s.state(), EngineState::Stopped);
    assert_eq!(
        enginex_engine::supervisor::failure_cause(&["couldn't bind HTTP server socket".into()]),
        enginex_engine::supervisor::PORT_BUSY
    );
}

#[tokio::test]
async fn ik_waits_even_when_the_previous_socket_allows_address_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let port = common::free_port();
    let addr = (std::net::Ipv4Addr::LOCALHOST, port);
    let previous = tokio::net::TcpSocket::new_v4().unwrap();
    previous.set_reuseaddr(true).unwrap();
    previous.bind(addr.into()).unwrap();
    // L'ancienne sonde aurait autorisé le lancement.
    drop(tokio::net::TcpListener::bind(addr).await.unwrap());
    let bin = dir.path().join("llama-server");
    std::os::unix::fs::symlink(common::fake_bin(), &bin).unwrap();
    let mut launch_spec = spec(bin, port);
    launch_spec.isolated_dir = Some(dir.path().to_owned());
    let s = sup(dir.path(), port, Duration::from_secs(10));
    let launch = s.start(launch_spec);
    tokio::pin!(launch);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut launch)
            .await
            .is_err()
    );
    drop(previous);
    launch.await.unwrap();
    until(&s, |st| matches!(st, EngineState::Ready { .. })).await;
    assert!(s.stop(false).await);
    assert_eq!(
        enginex_engine::supervisor::failure_cause(&[
            "couldn't bind to server socket: hostname=127.0.0.1 port=8081".into()
        ]),
        enginex_engine::supervisor::PORT_BUSY
    );
}
