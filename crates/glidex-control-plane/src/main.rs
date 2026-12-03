use glidex_control_plane::{api, auth, config, hypervisor, images, network, serve, state};

use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use tokio::signal;
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_status(msg: &str) {
    print!("  {}... ", msg);
    let _ = io::stdout().flush();
}

fn print_banner() {
    let db_path = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".glidex")
        .join("glidex.db");

    println!();
    println!("  ╔═══════════════════════════════════════════╗");
    println!("  ║            GlideX Control Plane           ║");
    println!("  ╚═══════════════════════════════════════════╝");
    println!();
    println!("  Version:   {}", VERSION);
    println!("  Database:  {}", db_path.display());
    println!();
}

fn check_kvm_access() -> Result<(), String> {
    let kvm_path = Path::new("/dev/kvm");

    if !kvm_path.exists() {
        return Err("/dev/kvm not found. KVM may not be enabled.\n\
             To enable KVM:\n  \
             1. Check if your CPU supports virtualization (Intel VT-x or AMD-V;\n     \
             on aarch64, a kernel booted at EL2)\n  \
             2. Enable virtualization in BIOS/UEFI\n  \
             3. Load the KVM module: sudo modprobe kvm_intel (or kvm_amd; on\n     \
             aarch64 KVM is built into the kernel)"
            .to_string());
    }

    // Check read/write access
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(kvm_path)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(
            "/dev/kvm exists but you don't have permission to access it.\n\
             To fix this, add your user to the kvm group:\n  \
             sudo usermod -aG kvm $USER\n\
             Then log out and log back in for the change to take effect."
                .to_string(),
        ),
        Err(e) => Err(format!("Failed to access /dev/kvm: {}", e)),
    }
}

const DETACHED_IN_SANDBOX: &str = "The detached VM runner (reconcile.vm_runner \"detached\", or \"auto\" outside a \
glidex-control-plane*.service unit) runs hypervisors as children of this process, but it \
runs with no_new_privs (a sandboxed unit), which drops cloud-hypervisor's CAP_NET_ADMIN, \
and the unit closes /dev/kvm. Set vm_runner \"systemd\" (\"auto\" picks it in the \
installed glidex-control-plane.service).";

/// `Some(())` when this process runs with `no_new_privs`, as under the
/// installed unit's sandbox.
fn no_new_privs() -> Option<()> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .any(|l| {
            l.split_once(':')
                .is_some_and(|(k, v)| k == "NoNewPrivs" && v.trim() == "1")
        })
        .then_some(())
}

#[tokio::main]
async fn main() {
    // `--store-writes <copy of raft/log.redb>` (spec/14-clustering.md §6.7): a
    // report on the Raft log's writes, then exit; before the banner, so its
    // output is only the report.
    {
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--store-writes") {
            std::process::exit(glidex_control_plane::cluster::store_writes::run(
                &args[i + 1..],
            ));
        }
    }

    // Print startup banner
    print_banner();

    // Initialize tracing
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                "glidex_control_plane=info,glidex_raftstore=info,tower_http=info".into()
            }),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Not fatal either: only image/disk operations need these.
    print_status("Checking disk tools");
    let missing: Vec<&str> = images::qemu_img::ALL_TOOLS
        .iter()
        .filter(|t| !t.available())
        .map(|t| t.name)
        .collect();
    if missing.is_empty() {
        println!("OK");
    } else {
        println!(
            "MISSING ({}; image and disk operations that need them will fail; run glidex-install)",
            missing.join(", ")
        );
    }

    // `--force-new-cluster [--from <snapshot>]` (spec/14-clustering.md §5.12): recovery, then exit.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--force-new-cluster") {
        let from = args
            .iter()
            .position(|a| a == "--from")
            .and_then(|i| args.get(i + 1))
            .map(std::path::PathBuf::from);
        let cfg = config::Config::load().unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1);
        });
        let db = state::VmManager::default_db_path_pub();
        match glidex_control_plane::cluster::manage::force_new_cluster(
            &db,
            from.as_deref(),
            &cfg.cluster,
        )
        .await
        {
            Ok(()) => {
                println!(
                    "A new single-voter cluster was started from {}. Start the control plane; re-join the other servers with fresh state.",
                    from.map(|f| f.display().to_string())
                        .unwrap_or_else(|| db.display().to_string())
                );
                return;
            }
            Err(e) => {
                eprintln!("force-new-cluster failed: {e}");
                std::process::exit(1);
            }
        }
    }

    // `--leave-removed` (spec/14-clustering.md §5.5 step 3): a node the cluster
    // removed becomes a standalone host, without its API (an agent's goes to
    // the servers, which refuse it now). Run with the service stopped.
    if args.iter().any(|a| a == "--leave-removed") {
        let db = state::VmManager::default_db_path_pub();
        match glidex_control_plane::cluster::manage::leave_removed_offline(&db).await {
            Ok((name, confirmed)) => {
                leave_ovn();
                println!(
                    "Left the cluster as {name} ({confirmed}): this host's cluster identity and key are gone. Start the control plane: it is standalone."
                );
                return;
            }
            Err(e) => {
                eprintln!("leaving failed, nothing changed: {e}");
                std::process::exit(1);
            }
        }
    }

    // `--rejoin-offline --server <ip:8842> [--advertise <ip:port>] [--tunnel-ip <ip>]`
    // (spec/14-clustering.md D37): an agent comes back as the same node, at a
    // new address if given, its rejoin token on stdin. Run with the service
    // stopped; started again, it uses the new certificate and identity.
    if args.iter().any(|a| a == "--rejoin-offline") {
        let value = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|i| args.get(i + 1))
                .cloned()
        };
        let fail = |e: String| -> ! {
            eprintln!("rejoining failed, nothing changed: {e}");
            std::process::exit(1);
        };
        let parsed = (|| -> Result<_, String> {
            let server = value("--server")
                .ok_or("--server <ip:8842> is needed")?
                .parse()
                .map_err(|_| "--server is <ip>:<port>")?;
            let advertise = value("--advertise")
                .map(|a| a.parse().map_err(|_| "--advertise is <ip>:<port>"))
                .transpose()?;
            let tunnel_ip = value("--tunnel-ip")
                .map(|t| t.parse().map_err(|_| "--tunnel-ip is an IP address"))
                .transpose()?;
            let mut token = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut token)
                .map_err(|e| format!("reading the token from stdin: {e}"))?;
            let token = token.trim().to_string();
            if token.is_empty() {
                return Err("no rejoin token on stdin".into());
            }
            Ok(glidex_control_plane::cluster::manage::RejoinOptions {
                server,
                token,
                node_id: None,
                advertise,
                tunnel_ip,
                listen: None,
            })
        })();
        let opts = parsed.unwrap_or_else(|e| fail(e));
        let cfg = config::Config::load().unwrap_or_else(|e| fail(e.to_string()));
        let db = state::VmManager::default_db_path_pub();
        match glidex_control_plane::cluster::manage::rejoin_offline(&db, &cfg, opts).await {
            Ok((name, advertise)) => {
                println!(
                    "Rejoined as {name} at {advertise}: a new certificate is in place. Start the control plane."
                );
                return;
            }
            Err(e) => fail(e.to_string()),
        }
    }

    // `--detach-offline` (spec/14-clustering.md §5.8.3): leave with this host's resources
    // while no server can be reached, then exit. Run with the service stopped.
    if args.iter().any(|a| a == "--detach-offline") {
        let db = state::VmManager::default_db_path_pub();
        match glidex_control_plane::cluster::departure::offline_detach(&db) {
            Ok(b) => {
                leave_ovn();
                println!(
                    "Detached: {} VM(s), {} disk(s) kept; this host's cluster identity and key are gone. Start the control plane: it is standalone.",
                    b.vm_ids.len(),
                    b.disk_ids.len()
                );
                println!(
                    "Changes made in the cluster since this node last synced are not included. On a server, run `gxctl node detach <node> --departed` so the cluster lets go (it rotates its CA)."
                );
                return;
            }
            Err(e) => {
                eprintln!("detach failed: {e}");
                std::process::exit(1);
            }
        }
    }

    // Configuration and identity (spec/11-security.md §5, §13). A bad config
    // file stops startup rather than falling back to defaults.
    print_status("Loading configuration");
    let cfg = match config::Config::load().and_then(|c| c.check().map(|_| c)) {
        Ok(c) => c,
        Err(e) => {
            println!("FAILED");
            eprintln!("\n{}", e);
            std::process::exit(1);
        }
    };
    println!("OK");

    glidex_control_plane::cluster::departure::EXIT_ON_DEPARTURE
        .store(true, std::sync::atomic::Ordering::Relaxed);

    // Create VM manager with persistence
    print_status("Opening database");
    let vm_manager = match state::VmManager::open_default(&cfg).await {
        Ok(manager) => manager,
        Err(e) => {
            println!("FAILED");
            eprintln!("\nFailed to initialize VM manager: {}", e);
            std::process::exit(1);
        }
    };
    println!("OK");
    vm_manager.configure(&cfg);
    if let Err(e) = vm_manager.check_pci_grant_names() {
        eprintln!("\nInvalid configuration: {}", e);
        std::process::exit(1);
    }

    // KVM (spec/12-reconciliation.md §13.3). Under the systemd runner the
    // hypervisors open /dev/kvm in their glidex-vm units, and this unit's
    // sandbox closes /dev: a missing device is reported, not fatal. Under
    // the detached runner they are this process's children and need it.
    print_status("Checking KVM access");
    if vm_manager.runner().kind_name() == "systemd" {
        // The VM units run as this user with these groups, and allow
        // /dev/kvm where this unit doesn't: its owner, group and mode tell.
        if glidex_control_plane::devaccess::vm_can_open(Path::new("/dev/kvm")) {
            println!("OK (VMs open it in their glidex-vm units)");
        } else if Path::new("/dev/kvm").exists() {
            println!("NO ACCESS (this user is not in the kvm group; no VM can start)");
        } else {
            println!("MISSING (/dev/kvm not found; no VM can start until KVM is enabled)");
        }
    } else if let Err(e) = no_new_privs()
        .map_or(Ok(()), |_| Err(DETACHED_IN_SANDBOX.to_string()))
        .and_then(|_| check_kvm_access())
    {
        println!("FAILED");
        eprintln!("\n{}", e);
        std::process::exit(1);
    } else {
        println!("OK");
    }

    // Load VMs and adopt the instances still running (spec/12-reconciliation.md
    // §9.4): nothing is launched or stopped before every VM was observed.
    // An agent starts from its cache: wait for it to be listed so that "not
    // listed yet" is never read as "no VMs" (09-networking.md §7.7).
    if let Some(link) = vm_manager.node_link() {
        print_status("Waiting for the cluster");
        if link.wait_ready(std::time::Duration::from_secs(20)).await {
            println!("OK");
        } else {
            println!("NO SERVER (running from the cache)");
        }
    }
    print_status("Loading VMs");
    if let Err(e) = vm_manager.initialize().await {
        println!("FAILED");
        eprintln!("\nFailed to initialize VMs from database: {}", e);
        std::process::exit(1);
    }
    let vms = vm_manager.list_vms().await;
    let running = vms.iter().filter(|v| v.status.instance.is_some()).count();
    println!(
        "OK ({} VMs, {} running, VM runner: {})",
        vms.len(),
        running,
        vm_manager.runner().kind_name()
    );

    // Firmware the installer or the host's packages left: imported as
    // firmware images once, so image VMs boot out of the box.
    for (key, result) in vm_manager.auto_import_firmware().await {
        use images::AutoImport;
        match result {
            AutoImport::Imported(name) => {
                tracing::info!(firmware = key, image = %name, "imported firmware")
            }
            AutoImport::Failed(e) => {
                tracing::warn!(firmware = key, "could not import firmware: {}", e)
            }
            _ => {}
        }
    }

    // Not fatal: kernel-boot VMs don't need it.
    for (ty, label, key) in [
        (
            hypervisor::HypervisorType::CloudHypervisor,
            "Cloud-Hypervisor",
            "cloudhv-edk2",
        ),
        (hypervisor::HypervisorType::Qemu, "QEMU", "ovmf"),
        (hypervisor::HypervisorType::Pylon, "Pylon", "cloudhv-edk2"),
    ] {
        print_status(&format!("Checking UEFI firmware ({})", label));
        match vm_manager.default_firmware_name(ty) {
            Some(name) => println!("OK (image {})", name),
            None => println!(
                "NONE (pull it for firmware boot: gxctl image pull --firmware {})",
                key
            ),
        }
    }

    // Networking is optional: without glidex-netd, VMs just have no NICs.
    print_status("Checking networking");
    // No network is made for the administrator: they create the ones they
    // want (node or cluster networks).
    match vm_manager.netd().probe() {
        (network::NetdAccess::Full, Ok(_)) => println!("OK"),
        (network::NetdAccess::Status, Ok(_)) => {
            println!("LIMITED (not in the glidex group; status only)")
        }
        (_, Err(e)) => println!("UNAVAILABLE ({})", e),
        (network::NetdAccess::None, Ok(_)) => println!("UNAVAILABLE"),
    }

    // The control loops (§9): from here on the VM controller drives every
    // VM toward its desired state.
    vm_manager.start_controllers();
    if let Err(e) = vm_manager.start_metering(&cfg.metering) {
        tracing::warn!("metering not started: {}", e);
    }

    // An agent has no API of its own: the servers' is the cluster's
    // (spec/14-clustering.md §4). Its glidex-ui sends browsers to a server
    // (spec/28-host-page.md W5).
    if vm_manager.node_link().is_some() {
        println!(
            "  Agent node: serving VMs for the cluster; node API on {}",
            vm_manager
                .cluster()
                .map(|c| c.identity.advertise.to_string())
                .unwrap_or_default()
        );
        // A standalone process before a restart into agent mode left its
        // API socket: gone, so gxctl finds no API here and says where to log in.
        let _ = std::fs::remove_file(cfg.api_socket_path());
        let mut servers = Vec::new();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        match auth::AuthService::new(vm_manager.database(), with_secrets_key(&cfg, &vm_manager)) {
            Ok(auth) => {
                vm_manager.set_secrets_key(auth.clone());
                let app_state = Arc::new(api::App {
                    manager: vm_manager.clone(),
                    auth,
                });
                let router = api::router(app_state.clone());
                vm_manager.set_api_router(router.clone());
                let app = router.layer(TraceLayer::new_for_http());
                // glidex-metad's socket: an agent finds its VM and asks the
                // leader for tokens (spec/29-workload-identity.md §15).
                let metad_sock = cfg.metad_socket_path();
                match serve::bind_unix(&metad_sock) {
                    Ok(l) => {
                        servers.push(tokio::spawn(serve::serve_unix(
                            l,
                            api::metad::router(app_state).layer(TraceLayer::new_for_http()),
                            api::Listener::Metad,
                            stop_rx.clone(),
                        )));
                    }
                    Err(e) => eprintln!(
                        "  Warning: cannot listen on {}: {}",
                        metad_sock.display(),
                        e
                    ),
                }
                let ui_sock = cfg.ui_socket_path();
                match serve::bind_unix(&ui_sock) {
                    Ok(l) => {
                        println!(
                            "  Listening on {} (Ui, browsers sent to a server)",
                            ui_sock.display()
                        );
                        servers.push(tokio::spawn(serve::serve_unix(
                            l,
                            app,
                            api::Listener::Ui,
                            stop_rx.clone(),
                        )));
                    }
                    Err(e) => eprintln!("  Warning: cannot listen on {}: {}", ui_sock.display(), e),
                }
            }
            Err(e) => eprintln!("  Warning: the web UI relay is off: {}", e),
        }
        println!("  Press Ctrl+C to shutdown");
        shutdown_signal().await;
        let _ = stop_tx.send(true);
        for s in servers {
            let _ = s.await;
        }
        return;
    }

    print_status("Loading authorization policies");
    let auth =
        match auth::AuthService::new(vm_manager.database(), with_secrets_key(&cfg, &vm_manager)) {
            Ok(a) => a,
            Err(e) => {
                println!("FAILED");
                eprintln!("\n{}", e);
                std::process::exit(1);
            }
        };
    // Only a node that can write does first-start setup; a cluster's other
    // servers find it in the replicated data.
    if vm_manager.database().can_write() {
        if let Err(e) = vm_manager
            .projects()
            .adopt_default_quotas(&cfg.quotas.default)
        {
            println!("WARNING (default project quotas: {})", e);
        }
        match auth.bootstrap(&vm_manager.default_project_id()) {
            Ok(made) if !made.is_empty() => println!("OK (administrators: {})", made.join(", ")),
            Ok(_) => println!("OK"),
            Err(e) => println!("WARNING (bootstrap: {})", e),
        }
    } else {
        println!("OK (follower: setup is the leader's)");
    }
    auth.watch_policies();
    // Pulled connectors' runs, where writes go (spec/19-tenancy.md §8.2).
    glidex_control_plane::directory::sync::spawn(auth.clone());
    glidex_control_plane::directory::issuer::spawn(auth.clone());

    vm_manager.set_secrets_key(auth.clone());
    let app_state = Arc::new(api::App {
        manager: vm_manager.clone(),
        auth,
    });
    // Feeds from the directories this cluster trusts (spec/19-tenancy.md D67).
    api::trust::spawn_feeds(app_state.clone());
    let cert_app = app_state.clone();
    // glidex-metad's own socket and router (spec/29-workload-identity.md W11);
    // as the leader, the app answers its nodes' metadata questions (§15).
    let metad_router = api::metad::router(app_state.clone()).layer(TraceLayer::new_for_http());
    vm_manager.set_api_app(app_state.clone());
    let router = api::router(app_state);
    vm_manager.set_api_router(router.clone());
    let app = router.layer(TraceLayer::new_for_http());

    let mut tls = match serve::tls_setup(&cfg.tls) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("TLS: {}", e);
            std::process::exit(1);
        }
    };
    // Local clients (gxctl, a hand-started UI) trust the published copy
    // (spec/11-security.md §5.1.1).
    let run_dir = glidex_control_plane::paths::run_dir();
    match &tls {
        Some(t) => {
            if let Err(e) = glidex_tls::publish(&t.cert, &run_dir) {
                eprintln!("  Warning: cannot publish the TLS certificate: {}", e);
            }
        }
        None => glidex_tls::unpublish(&run_dir),
    }
    let (tcp, failed) = serve::bind_tcp(&cfg.listen);
    for (addr, e) in failed {
        eprintln!("  Warning: cannot listen on {}: {}", addr, e);
    }
    let api_sock = cfg.api_socket_path();
    let ui_sock = cfg.ui_socket_path();
    let metad_sock = cfg.metad_socket_path();
    let unix: Vec<(tokio::net::UnixListener, api::Listener, std::path::PathBuf)> = [
        (api_sock, api::Listener::Api),
        (ui_sock, api::Listener::Ui),
        (metad_sock, api::Listener::Metad),
    ]
    .into_iter()
    .filter_map(|(path, kind)| match serve::bind_unix(&path) {
        Ok(l) => Some((l, kind, path)),
        Err(e) => {
            eprintln!("  Warning: cannot listen on {}: {}", path.display(), e);
            None
        }
    })
    .collect();
    if tcp.is_empty() && unix.is_empty() {
        eprintln!("No usable listen address");
        std::process::exit(1);
    }
    println!();
    let scheme = if tls.is_some() { "https" } else { "http" };
    for l in &tcp {
        println!("  Listening on {}://{}", scheme, l.local_addr().unwrap());
    }
    if let Some(t) = &tls {
        println!(
            "  TLS:       {} ({}{})",
            t.cert.display(),
            if t.self_signed {
                "self-signed"
            } else {
                "configured"
            },
            if t.generated { ", generated now" } else { "" }
        );
        println!("  SHA-256:   {}", t.fingerprint);
        tracing::info!(cert = %t.cert.display(), fingerprint = %t.fingerprint, self_signed = t.self_signed, "TLS certificate");
    }
    // Replaced certificate files are served without a restart, and
    // published again for local clients (spec/21-tailscale-tls.md §4.1);
    // a renewal once the directories that trust this cluster know it
    // (spec/19-tenancy.md D90).
    if let Some(files) = tls.as_mut().and_then(|t| t.files.take()) {
        let run_dir = run_dir.clone();
        glidex_control_plane::api_cert::serving(&cert_app, &files.slot.get());
        let gate_app = cert_app.clone();
        files.watch_gated(
            glidex_tls::RELOAD_EVERY,
            move |new, old| glidex_control_plane::api_cert::gate(&gate_app, new, old),
            move |f| {
                let key = f.slot.get();
                let fingerprint = glidex_tls::fingerprint_certified(&key);
                tracing::info!(cert = %f.cert.display(), %fingerprint, "TLS certificate reloaded");
                glidex_control_plane::api_cert::serving(&cert_app, &key);
                if let Err(e) = glidex_tls::publish(&f.cert, &run_dir) {
                    tracing::warn!("cannot publish the reloaded TLS certificate: {}", e);
                }
            },
        );
    }
    for (_, kind, path) in &unix {
        println!("  Listening on {} ({:?})", path.display(), kind);
    }
    println!("  Press Ctrl+C to shutdown");
    println!();

    // SIGHUP's default action would end the process, and systemd counts
    // that as a clean exit (no restart). A hangup only ever comes from a
    // terminal going away, never a request to stop, so log and carry on.
    #[cfg(unix)]
    {
        let mut hangup = signal::unix::signal(signal::unix::SignalKind::hangup())
            .expect("Failed to install SIGHUP handler");
        tokio::spawn(async move {
            while hangup.recv().await.is_some() {
                tracing::warn!("SIGHUP received; ignoring (use SIGTERM to stop)");
            }
        });
    }

    // One shutdown signal fans out to every listener. VMs keep running:
    // they belong to their glidex-vm-shim, not to us (D1).
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let servers: Vec<_> = tcp
        .into_iter()
        .map(|l| {
            tokio::spawn(serve::serve_tcp(
                l,
                app.clone(),
                tls.as_ref().map(|t| t.acceptor.clone()),
                stop_rx.clone(),
            ))
        })
        .chain(unix.into_iter().map(|(l, kind, _)| {
            let router = match kind {
                api::Listener::Metad => metad_router.clone(),
                _ => app.clone(),
            };
            tokio::spawn(serve::serve_unix(l, router, kind, stop_rx.clone()))
        }))
        .collect();
    shutdown_signal().await;
    let _ = stop_tx.send(true);
    for s in servers {
        let _ = s.await;
    }
    // A clean shutdown leaves the state flushed (spec/14-clustering.md
    // D31): the next start re-applies nothing from the log.
    if let Err(e) = vm_manager.database().checkpoint() {
        tracing::warn!("the state's checkpoint at shutdown failed: {e}");
    }
    // Asked to come back in another mode (now a cluster agent).
    if glidex_control_plane::restart::is_requested() {
        std::process::exit(glidex_control_plane::restart::EXIT_CODE);
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
        _ = glidex_control_plane::restart::requested() => {},
    }

    println!();
    tracing::info!("Shutdown signal received; VMs keep running");
}

/// After an offline leave: stop being an OVN chassis (netd `LeaveOvn`), or
/// the host's `ovn-controller` keeps registering with the cluster it left.
/// netd refuses while a VM port is still on `br-int` (a VM kept by an
/// offline detach): it is only a warning then.
fn leave_ovn() {
    let netd = network::Netd::from_env();
    match netd.call::<serde_json::Value>(glidex_netd::proto::Op::LeaveOvn { confirm: true }) {
        Ok(_) => println!("This host is no longer an OVN chassis."),
        Err(e) => eprintln!(
            "Warning: still an OVN chassis ({e}); stop ovn-controller once nothing is on br-int."
        ),
    }
}

/// The configuration with the secrets key file defaulted to `secrets.kek`
/// beside the database (spec/19-tenancy.md §13).
fn with_secrets_key(cfg: &config::Config, vm_manager: &state::VmManager) -> config::Config {
    let mut c = cfg.clone();
    if c.auth.secrets_key.is_none() {
        c.auth.secrets_key = vm_manager.db_path().parent().map(|d| d.join("secrets.kek"));
    }
    c
}
