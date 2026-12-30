//! Ubuntu-only foreground inventory reporter. Never changes drivers, daemons or GPU jobs.
#[path = "node_agent/client.rs"]
mod diagnostic_client;
#[path = "node_agent/diagnostics.rs"]
mod diagnostics;
#[path = "node_agent/installer.rs"]
mod installer;
#[path = "node_agent/notebook_client.rs"]
mod notebook_client;
#[path = "node_agent/notebook_docker_stream.rs"]
mod notebook_docker_stream;
#[path = "node_agent/notebook_executor.rs"]
mod notebook_executor;
#[path = "node_agent/notebook_gpu_probe.rs"]
mod notebook_gpu_probe;
#[path = "node_agent/notebook_http.rs"]
mod notebook_http;
#[path = "node_agent/notebook_relay.rs"]
mod notebook_relay;
#[path = "node_agent/notebook_runtime.rs"]
mod notebook_runtime;
#[path = "node_agent/notebook_stdio.rs"]
mod notebook_stdio;
use cbgpu_gpu_enrollment::{GpuHealth, Health, Report, hex, unhex};
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    url: String,
    node_id: String,
    school_id: String,
    credential_version: i64,
    sequence: i64,
    private_key: String,
}
fn lock_identity(path: &Path) -> Result<std::fs::File, Box<dyn std::error::Error>> {
    if !path.is_absolute() {
        return Err("Use an absolute identity file".into());
    }
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(lock_path)?;
    fs2::FileExt::try_lock_exclusive(&file)?;
    Ok(file)
}
fn ubuntu() -> bool {
    std::env::consts::OS == "linux"
        && std::fs::read_to_string("/etc/os-release").is_ok_and(|s| {
            s.lines()
                .any(|l| matches!(l, "ID=ubuntu" | "ID=\"ubuntu\""))
        })
}
fn private_read(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let m = std::fs::symlink_metadata(path)?;
    if !m.is_file() {
        return Err("Use a private regular credential file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if m.permissions().mode() & 0o077 != 0 {
            return Err("Credential file requires mode600".into());
        }
    }
    Ok(std::fs::read_to_string(path)?)
}
fn write(path: &Path, identity: &Identity, new: bool) -> Result<(), Box<dyn std::error::Error>> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or("Use an absolute identity-file path")?;
    if !path.is_absolute() {
        return Err("Use an absolute identity-file path".into());
    }
    if !new {
        private_read(path)?;
    }
    let tmp = parent.join(format!(".cbgpu-node-{}.tmp", hex(&random()?)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(&tmp)?;
    use std::io::Write;
    f.write_all(&serde_json::to_vec(identity)?)?;
    f.sync_all()?;
    if new {
        if let Err(e) = std::fs::hard_link(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
    } else {
        std::fs::rename(&tmp, path)?;
    }
    let _ = std::fs::remove_file(tmp);
    Ok(())
}
fn random() -> Result<[u8; 32], Box<dyn std::error::Error>> {
    let mut b = [0; 32];
    getrandom::fill(&mut b).map_err(|_| "Secure randomness unavailable")?;
    Ok(b)
}
fn endpoint(value: &str) -> Result<String, Box<dyn std::error::Error>> {
    let u = url::Url::parse(value)?;
    if u.scheme() != "https"
        || u.host_str().is_none()
        || u.port_or_known_default() != Some(443)
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || u.path() != "/"
    {
        return Err(
            "Registry must be a bare HTTPS origin with system-trusted TLS; no insecure option"
                .into(),
        );
    }
    Ok(value.trim_end_matches('/').into())
}
/// `only` limits what this node offers; the other GPUs stay with the host operator and are never reported.
fn collect(only: Option<&str>) -> Result<Health, Box<dyn std::error::Error>> {
    let output = std::process::Command::new(cbgpu_gpu_enrollment::nvidia_path::trusted()?)
        .args([
            "--query-gpu=index,name,memory.total,memory.used,utilization.gpu,uuid",
            "--format=csv,noheader,nounits",
        ])
        .output()?;
    if !output.status.success() || output.stdout.len() > 16000 {
        return Err("Existing NVIDIA driver inventory unavailable; nothing changed".into());
    }
    let text = std::str::from_utf8(&output.stdout)?;
    let mut gpus = vec![];
    for line in text.lines() {
        let p = line.split(',').map(str::trim).collect::<Vec<_>>();
        if p.len() != 6 {
            return Err("Unsupported NVIDIA inventory response".into());
        }
        gpus.push(GpuHealth {
            index: p[0].parse()?,
            hardware_uuid: Some(p[5].into()),
            name: p[1].into(),
            memory_total_mib: p[2].parse()?,
            memory_used_mib: p[3].parse()?,
            utilization_percent: p[4].parse()?,
        });
    }
    if let Some(only) = only {
        gpus.retain(|g: &GpuHealth| {
            g.hardware_uuid
                .as_deref()
                .is_some_and(|u| u.eq_ignore_ascii_case(only))
        });
        if gpus.is_empty() {
            return Err("Selected GPU is not present; nothing reported".into());
        }
    }
    Ok(Health {
        agent_version: env!("CARGO_PKG_VERSION").into(),
        os: "ubuntu".into(),
        gpus,
    })
}
async fn post(
    client: &reqwest::Client,
    url: &str,
    payload: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let r = client.post(url).json(&payload).send().await?;
    if !r.status().is_success() {
        return Err(
            "Registry rejected the request; credentials and response bodies are not logged".into(),
        );
    }
    Ok(r.json().await?)
}
async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.first().is_some_and(|s| s == "--help") {
        println!(
            "Ubuntu node agent (inventory by default). init <https-origin> <private-token-file> <absolute-new-identity-file>; report <private-identity-file> [--diagnostics <private-server-trust-json>]; run <private-identity-file> [--diagnostics <private-server-trust-json>]. Diagnostics are opt-in DIAGNOSTICS_ONLY, not notebook-ready. diagnose; setup [--install-user-service] (interactive private-file enrollment); install-user-service <private-identity-file> [--apply] (default PLAN only). Optional user service reports inventory, never executes jobs. Boot/logout continuity requires separately verified lingering. No root controller or driver changes. Explicit setup: setup --install-user-service --notebooks <private-policy-json>. Separate service plan: install-executor-user-service <identity> <policy> [--apply]. Explicit foreground notebook mode: run <private-identity-file> --notebooks <private-protocol3-policy-json>; requires separately approved Docker access, existing NVIDIA toolkit and pre-pulled approved image. Temporary workspace only. Inventory installation never grants Docker permissions."
        );
        return Ok(());
    }
    if args.first().is_some_and(|s| s == "diagnose") && args.len() == 1 {
        println!(
            "{}",
            installer::diagnose(
                &std::fs::read_to_string("/etc/os-release").unwrap_or_default(),
                std::env::consts::ARCH,
                &installer::RealCommands
            )
        );
        return Ok(());
    }
    // Accepted by the two notebook-mode commands and plain inventory reporting, where it only selects
    // the reported GPU; anything else fails as an unknown argument.
    let wsl_shared = args
        .last()
        .is_some_and(|s| installer::wsl_flag(s).is_some())
        && ((args.len() == 5 && args[0] == "run" && args[2] == "--notebooks")
            || (matches!(args.len(), 4 | 5) && args[0] == "install-executor-user-service")
            || (args.len() == 3 && matches!(args[0].as_str(), "report" | "run")));
    let wsl_gpu = if wsl_shared {
        args.pop().and_then(|s| installer::wsl_flag(&s).flatten())
    } else {
        None
    };
    let mut install_after_setup = false;
    let mut notebook_setup_policy: Option<std::path::PathBuf> = None;
    if args.first().is_some_and(|s| s == "setup") {
        use std::io::{IsTerminal, Write};
        if !(args.len() == 1
            || (args.len() == 2 && args[1] == "--install-user-service")
            || (args.len() == 4 && args[1] == "--install-user-service" && args[2] == "--notebooks"))
            || !std::io::stdin().is_terminal()
        {
            return Err(
                "Interactive setup requires a terminal; use init with private files for automation"
                    .into(),
            );
        }
        if !ubuntu() {
            return Err("Ubuntu setup only; no files changed".into());
        }
        if args.len() == 4 {
            let policy = std::path::PathBuf::from(&args[3]);
            notebook_client::Policy::read(&policy)?;
            notebook_setup_policy = Some(policy);
            println!(
                "Explicit temporary notebook mode: existing Docker/NVIDIA-toolkit access and the approved image are required. No permissions or drivers are installed. Notebook workspace is temporary and removed after the reservation."
            );
        }
        println!(
            "CBGPU signed inventory setup. No jobs, drivers or existing controllers are changed. Credentials stay in private files; never paste them here."
        );
        fn prompt(label: &str) -> Result<String, Box<dyn std::error::Error>> {
            print!("{label}: ");
            std::io::stdout().flush()?;
            let mut value = String::new();
            std::io::stdin().read_line(&mut value)?;
            Ok(value.trim().into())
        }
        let origin = prompt("Registry HTTPS origin (for example https://cbgpu.com)")?;
        let token = prompt("Absolute enrollment JSON file (mode600)")?;
        let home = std::env::var_os("HOME").ok_or("Home directory unavailable")?;
        let default = std::path::PathBuf::from(home).join(".config/cbgpu-node/identity.json");
        let identity = prompt(&format!(
            "New absolute identity path [{}]",
            default.display()
        ))?;
        let identity = if identity.is_empty() {
            default
        } else {
            identity.into()
        };
        installer::prepare_identity_parent(&identity)?;
        install_after_setup = args.len() == 2 || args.len() == 4;
        args = vec![
            "init".into(),
            origin,
            token,
            identity.to_str().ok_or("Invalid identity path")?.into(),
        ];
    }
    if args
        .first()
        .is_some_and(|s| s == "install-executor-user-service")
    {
        if !(args.len() == 3 || (args.len() == 4 && args[3] == "--apply")) {
            return Err(
                "Use install-executor-user-service <private identity> <private policy> [--apply]"
                    .into(),
            );
        }
        if !ubuntu() {
            return Err("Ubuntu user service only".into());
        }
        private_read(Path::new(&args[1]))?;
        notebook_client::Policy::read(Path::new(&args[2]))?;
        let home = std::env::var_os("HOME").ok_or("Home unavailable")?;
        let mut plan = installer::executor_plan(
            Path::new(&home),
            &std::env::current_exe()?,
            Path::new(&args[1]),
            Path::new(&args[2]),
        )?;
        if wsl_shared {
            installer::allow_wsl_shared(&mut plan, wsl_gpu.as_deref())?;
            println!(
                "WSL shared visibility requested: notebooks on this host can reach every GPU; reservations are cooperative, not isolated."
            );
        }
        if args.len() == 4 {
            installer::apply(&plan, &installer::RealCommands)?;
            println!(
                "Explicit notebook user service enabled; no Docker access or driver permissions granted. Boot/logout continuity still requires verified lingering."
            );
        } else {
            println!(
                "PLAN ONLY: {}. Add --apply only after reviewing temporary notebook execution and existing Docker/toolkit access.",
                plan.unit.display()
            );
        }
        return Ok(());
    }
    if args.first().is_some_and(|s| s == "install-user-service") {
        if !(args.len() == 2 || (args.len() == 3 && args[2] == "--apply")) {
            return Err("Use install-user-service <private identity> [--apply]".into());
        }
        if !ubuntu() {
            return Err("Ubuntu user service only".into());
        }
        private_read(Path::new(&args[1]))?;
        let home = std::env::var_os("HOME").ok_or("Home unavailable")?;
        let plan = installer::plan(
            Path::new(&home),
            &std::env::current_exe()?,
            Path::new(&args[1]),
        )?;
        if args.len() == 3 {
            installer::apply(&plan, &installer::RealCommands)?;
            println!(
                "New user inventory service enabled. Logout/boot continuity requires separately verified lingering; no executor installed."
            );
        } else {
            println!(
                "PLAN ONLY: new unit {}. Re-run with --apply to install this executable and enable only cbgpu-node-inventory.service. User lingering is NOT assumed.",
                plan.unit.display()
            );
        }
        return Ok(());
    }
    if !ubuntu() {
        return Err(
            "Supported node OS: Ubuntu Linux with working NVIDIA driver; no changes made".into(),
        );
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    match args.first().map(String::as_str) {
        Some("init") if args.len() == 4 => {
            let url = endpoint(&args[1])?;
            let target = Path::new(&args[3]);
            let _lock = lock_identity(target)?;
            if target.exists() {
                return Err("Identity file already exists; refusing replacement".into());
            }
            // Persist key and the expected registry identity before consuming the one-use token.
            // A lost enrollment response can then be followed by `report` without losing the key.
            let enrollment: Value = serde_json::from_str(&private_read(Path::new(&args[2]))?)?;
            let token = enrollment["token"]
                .as_str()
                .ok_or("Save the complete enrollment JSON to the private file")?;
            let key = SigningKey::from_bytes(&random()?);
            let identity = Identity {
                url: url.clone(),
                node_id: enrollment["node_id"]
                    .as_str()
                    .ok_or("Missing node identity")?
                    .into(),
                school_id: enrollment["school_id"]
                    .as_str()
                    .ok_or("Missing school identity")?
                    .into(),
                credential_version: 1,
                sequence: 0,
                private_key: hex(&key.to_bytes()),
            };
            write(target, &identity, true)?;
            let response = post(
                &client,
                &format!("{url}/v1/gpu/enroll"),
                json!({"token":token,"public_key":hex(key.verifying_key().as_bytes())}),
            )
            .await?;
            if response["node_id"].as_str() != Some(identity.node_id.as_str())
                || response["school_id"].as_str() != Some(identity.school_id.as_str())
                || response["credential_version"].as_i64() != Some(1)
            {
                return Err("Registry identity mismatch; key preserved, no report sent".into());
            }
            println!("Private node identity saved. No execution or sharing enabled.");
            if install_after_setup {
                let home = std::env::var_os("HOME").ok_or("Home unavailable")?;
                let plan = if let Some(policy) = &notebook_setup_policy {
                    installer::executor_plan(
                        Path::new(&home),
                        &std::env::current_exe()?,
                        target,
                        policy,
                    )?
                } else {
                    installer::plan(Path::new(&home), &std::env::current_exe()?, target)?
                };
                installer::apply(&plan, &installer::RealCommands)?;
                println!(
                    "Requested user node service enabled; boot/logout continuity depends on verified lingering."
                );
            } else {
                println!(
                    "Next: use install-user-service with the private identity file to review the optional service plan."
                );
            }
        }
        Some("report" | "run")
            if args.len() == 2
                || (args.len() == 4
                    && (args[2] == "--diagnostics"
                        || (args[0] == "run" && args[2] == "--notebooks"))) =>
        {
            let path = Path::new(&args[1]);
            let _lock = lock_identity(path)?;
            let mut diagnostics_client = None;
            let mut notebook_task = None;
            let mut failures = 0u32;
            loop {
                let mut identity: Identity = serde_json::from_str(&private_read(path)?)?;
                let url = endpoint(&identity.url)?;
                let key = SigningKey::from_bytes(
                    &unhex::<32>(&identity.private_key).ok_or("Invalid node key")?,
                );
                if args.len() == 4 && args[2] == "--notebooks" && notebook_task.is_none() {
                    let identity_path = path.to_owned();
                    let policy_path = std::path::PathBuf::from(&args[3]);
                    let origin = url.clone();
                    let node = identity.node_id.clone();
                    let version = identity.credential_version;
                    let notebook_key = key.clone();
                    let notebook_gpu = wsl_gpu.clone();
                    notebook_task = Some(tokio::spawn(async move {
                        if notebook_runtime::run(
                            &identity_path,
                            &policy_path,
                            &origin,
                            &node,
                            version,
                            notebook_key,
                            wsl_shared,
                            notebook_gpu,
                        )
                        .await
                        .is_err()
                        {
                            eprintln!(
                                "Notebook mode stopped safely or needs operator inspection; secrets suppressed."
                            );
                        }
                    }));
                }
                if args.len() == 4 && args[2] == "--diagnostics" {
                    if diagnostics_client.is_none() {
                        diagnostics_client = Some(diagnostic_client::Client::open(
                            path,
                            Path::new(&args[3]),
                            &url,
                            &identity.node_id,
                            identity.credential_version,
                            key.clone(),
                            client.clone(),
                        )?);
                    }
                    if !diagnostics_client.as_ref().is_some_and(|value| {
                        value.matches(&url, &identity.node_id, identity.credential_version, &key)
                    }) {
                        return Err("Diagnostic identity changed".into());
                    }
                }
                identity.sequence = identity
                    .sequence
                    .checked_add(1)
                    .ok_or("Sequence exhausted")?;
                let report = Report {
                    node_id: identity.node_id.clone(),
                    credential_version: identity.credential_version,
                    sequence: identity.sequence,
                    reported_at: SystemTime::now()
                        .duration_since(UNIX_EPOCH)?
                        .as_secs()
                        .try_into()?,
                    health: collect(wsl_gpu.as_deref())?,
                };
                if !cbgpu_gpu_enrollment::validate_report(&report) {
                    return Err("Unsupported GPU inventory; no report sent".into());
                }
                let signature = hex(&key.sign(&serde_json::to_vec(&report)?).to_bytes());
                write(path, &identity, false)?;
                if let Err(error) = post(
                    &client,
                    &format!("{url}/v1/gpu/report"),
                    json!({"report":report,"signature":signature}),
                )
                .await
                {
                    if args[0] == "report" {
                        return Err(error);
                    }
                    let delay = installer::retry_seconds(failures);
                    failures = failures.saturating_add(1);
                    eprintln!(
                        "Inventory unavailable; retrying in {delay}s. No execution authority assumed; secret details suppressed."
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                    continue;
                }
                failures = 0;
                println!("Signed inventory accepted; no execution or sharing.");
                if let Some(control) = diagnostics_client.as_mut() {
                    match control
                        .tick(std::sync::Arc::new(diagnostics::Nvidia::default()))
                        .await
                    {
                        Ok(_) => println!(
                            "Optional diagnostic control checked; sharing remains disabled."
                        ),
                        Err(_) => eprintln!(
                            "Optional diagnostic control unavailable; no authority assumed."
                        ),
                    }
                }
                if args[0] == "report" {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        }
        _ => return Err(
            "Use --help; enrollment tokens are read from private files, never command arguments"
                .into(),
        ),
    }
    Ok(())
}
fn main() {
    // Must run before constructing Tokio: the sandbox helper needs only two bounded stdio threads.
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.as_slice() == ["__notebook-stdio"] {
        if notebook_stdio::run().is_err() {
            std::process::exit(1)
        }
        return;
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(_) => {
            eprintln!("Node runtime unavailable");
            std::process::exit(1)
        }
    };
    if runtime.block_on(run()).is_err() {
        eprintln!(
            "Node operation failed. Check private file permissions, Ubuntu/NVIDIA support, registry availability and enrollment validity; secret details suppressed."
        );
        std::process::exit(1)
    }
}
