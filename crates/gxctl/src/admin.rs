//! Logging in and out, login profiles (spec/11-security.md §5,
//! spec/17-gxctl-auth.md §6). The access commands (`project`, `token`,
//! `policy`, …) are in `access.rs`, the network ones in `network.rs`, the
//! cluster ones in `cluster.rs`.

use crate::access;
use crate::client::{self, ApiClient};
use crate::config;
use crate::{flag_value, flag_values, format_unix_time, has_flag, prompt, prompt_hidden};
use colored::Colorize;
use glidex_api::proto::glidex::auth::v1 as login_pb;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

use crate::tenancy::{err, usage};

/// Positional arguments: everything that isn't a `--flag` or the value
/// of one of `valued` flags.
pub(crate) fn positional<'a>(args: &[&'a str], valued: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if valued.contains(&a) {
            i += 2;
            continue;
        }
        if !a.starts_with("--") {
            out.push(a);
        }
        i += 1;
    }
    out
}

// ---- login / logout / ui ------------------------------------------

pub async fn login(client: &ApiClient, args: &[&str]) {
    if client.is_unix() {
        println!(
            "{} No login needed: on {} the control plane identifies you by your Unix account (see 'whoami').",
            "Info:".cyan(),
            client.describe()
        );
        return;
    }
    let Some(path) = client::token_path() else {
        return err("no configuration directory (HOME unset?)");
    };
    let mut minted: Option<String> = None;
    let token = if has_flag(args, "--oidc") {
        match device_login_named(client, "gxctl", None, None, flag_value(args, "--connector")).await
        {
            Some((t, id)) => {
                minted = Some(id);
                t
            }
            None => return,
        }
    } else if has_flag(args, "--token") {
        let t = Zeroizing::new(prompt_hidden("Access token (input hidden): "));
        if t.trim().is_empty() {
            return err("no token given");
        }
        Zeroizing::new(t.trim().to_string())
    } else {
        return usage(
            "Usage: login --oidc [--connector ID] | --token   (over the local socket no login is needed)",
        );
    };
    // Check the token before saving it.
    let previous = client::load_token().ok().flatten();
    client.set_token(Some(token.clone()));
    match access::who_am_i(client).await {
        Ok(w) => {
            if let Err(e) = client::save_token_file(&path, &token) {
                return err(e);
            }
            let who = access::user_name(&w).unwrap_or("service account");
            println!(
                "{} logged in as {}; token saved to {} (mode 0600)",
                "OK:".green(),
                who.yellow(),
                path.display()
            );
            if std::env::var_os("GLIDEX_TOKEN").is_some() {
                println!(
                    "{} GLIDEX_TOKEN is set and takes precedence in new gxctl sessions.",
                    "Note:".dimmed()
                );
            }
        }
        Err(e) => {
            if let Some(id) = &minted {
                revoke_minted(client, id).await;
            }
            client.set_token(previous);
            err(format!("the token was not accepted: {}", e));
        }
    }
}

/// The OIDC connector a login without `--connector` uses (A14): the
/// server's only one; one picked at a terminal when it has several;
/// `None` (the server's first, `/auth/oidc`) when it lists none, as an
/// older server does.
async fn pick_oidc_connector(
    cl: &ApiClient,
    given: Option<&str>,
    interactive: bool,
) -> Result<Option<String>, String> {
    if let Some(c) = given {
        return Ok(Some(c.to_string()));
    }
    let found: login_pb::DiscoverResponse = match cl
        .send(Method::POST, "/auth/discover", Some(&json!({})))
        .await
    {
        Ok(r) if r.status.is_success() => serde_json::from_slice(&r.body).unwrap_or_default(),
        _ => return Ok(None),
    };
    let oidc: Vec<(String, String)> = found
        .connectors
        .iter()
        // The server's `Kind::is_oidc`: Google and JumpCloud sign in
        // with OIDC too.
        .filter(|c| matches!(c.kind.as_str(), "oidc" | "google" | "jumpcloud"))
        .map(|c| (c.id.clone(), c.display_name.clone()))
        .collect();
    choose_connector(&oidc, interactive, prompt)
}

/// A14's choice among `(id, display name)` pairs; `ask` reads the answer
/// at a terminal.
fn choose_connector(
    oidc: &[(String, String)],
    interactive: bool,
    ask: impl FnOnce(&str) -> String,
) -> Result<Option<String>, String> {
    let shown = |(id, name): &(String, String)| {
        if name.is_empty() || name == id {
            id.clone()
        } else {
            format!("{name} ({id})")
        }
    };
    match oidc {
        [] => Ok(None),
        [one] => Ok(Some(one.0.clone())),
        many if !interactive => Err(format!(
            "this server has several OIDC connectors: {}; pick one with --connector ID",
            many.iter().map(shown).collect::<Vec<_>>().join(", ")
        )),
        many => {
            println!("This server signs in with several identity providers:");
            for (i, c) in many.iter().enumerate() {
                println!("  {}. {}", i + 1, shown(c));
            }
            let a = ask("Which one? [1]: ");
            let a = a.trim();
            if a.is_empty() {
                return Ok(Some(many[0].0.clone()));
            }
            a.parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| many.get(n))
                .or_else(|| many.iter().find(|c| c.0 == a))
                .map(|c| Some(c.0.clone()))
                .ok_or_else(|| format!("'{a}' is none of them; pick one with --connector ID"))
        }
    }
}

/// What a login can use when OIDC is off, from server-info's `methods`.
fn methods_offered(info: &Value) -> String {
    let mut m = Vec::new();
    if info["methods"]["pam"] == json!(true) {
        m.push("--pam-user USER");
    }
    m.push("--token (piped or prompted)");
    m.join(" or ")
}

/// OAuth device flow through the control plane (spec §5.4), with the
/// token named for its profile and the `device`/`client` metadata stamped
/// so `auth token list` and the audit trail say which machine and which
/// gxctl asked (A8).
///
/// `connector` picks an OIDC connector of the directory
/// (`/auth/c/{id}/device`); without one, the first.
async fn device_login_named(
    client: &ApiClient,
    token_name: &str,
    device: Option<&str>,
    client_id: Option<&str>,
    connector: Option<&str>,
) -> Option<(Zeroizing<String>, String)> {
    let base = match connector {
        Some(c) => format!("/auth/c/{}", client::enc(c)),
        None => "/auth/oidc".to_string(),
    };
    let start: Value = match client
        .request_json(Method::POST, &format!("{base}/device"), Some(json!({})))
        .await
    {
        Ok(v) => v,
        Err(e) => {
            err(e);
            return None;
        }
    };
    // The proto's JSON: `interval` and `expires_in` are 64-bit, so strings
    // ("1800"); read as plain numbers they fell back to 600 s, and a code
    // expired here long before the IdP's.
    let start: login_pb::StartDeviceResponse = match serde_json::from_value(start) {
        Ok(v) => v,
        Err(e) => {
            err(format!("the control plane's device start: {e}"));
            return None;
        }
    };
    let code = start.device_code.clone();
    let mut interval = if start.interval == 0 {
        5
    } else {
        start.interval
    }
    .max(1);
    let expires = if start.expires_in == 0 {
        600
    } else {
        start.expires_in
    };
    println!(
        "To log in, open:\n\n    {}\n",
        start.verification_uri.cyan().bold()
    );
    println!("and enter the code:  {}", start.user_code.yellow().bold());
    if let Some(u) = start
        .verification_uri_complete
        .as_deref()
        .filter(|u| !u.is_empty())
    {
        println!("(or open {} directly)", u);
    }
    println!("Waiting for you to finish (Ctrl-C to cancel)...");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(expires);
    let mut body = json!({ "device_code": code, "token_name": token_name });
    if let Some(d) = device {
        body["device"] = json!(d);
    }
    if let Some(c) = client_id {
        body["client"] = json!(c);
    }
    while std::time::Instant::now() < deadline {
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(interval)) => {}
            _ = tokio::signal::ctrl_c() => {
                println!("Cancelled");
                return None;
            }
        }
        let r = match client
            .send(Method::POST, &format!("{base}/device/poll"), Some(&body))
            .await
        {
            Ok(r) => r,
            Err(e) => {
                err(e);
                return None;
            }
        };
        match r.status {
            StatusCode::ACCEPTED => continue,
            StatusCode::TOO_MANY_REQUESTS => {
                interval += 5;
                continue;
            }
            st if st.is_success() => {
                let v: Option<login_pb::PollDeviceResponse> = serde_json::from_slice(&r.body).ok();
                return match v.as_ref().and_then(|v| v.issued.as_option()) {
                    Some(i) => Some((Zeroizing::new(i.token.clone()), i.token_id.clone())),
                    None => {
                        err("the control plane returned no token");
                        None
                    }
                };
            }
            st => {
                err(client::render_error(st, &r.body, true));
                return None;
            }
        }
    }
    err("the login code expired; run 'login --oidc' again");
    None
}

/// A login minted a token and then its check failed (17-gxctl-auth.md
/// A11): revoke it with itself, so a failed login leaves no live token.
/// REST, not an RPC: the RPC may be what failed (a relay refusing the
/// protocol). The client must hold the minted token.
async fn revoke_minted(cl: &ApiClient, id: &str) {
    let path = format!("/tokens/{}", client::enc(id));
    match cl.send(Method::DELETE, &path, None).await {
        Ok(r) if r.status.is_success() || r.status == StatusCode::NOT_FOUND => {
            println!(
                "{} the token this login made ({id}) is revoked",
                "Note:".dimmed()
            );
        }
        Ok(r) => eprintln!(
            "{} the token this login made ({id}) could not be revoked: {}\n  revoke it from a working login: gxctl token revoke {id}",
            "Warning:".yellow(),
            client::render_error(r.status, &r.body, true)
        ),
        Err(e) => eprintln!(
            "{} the token this login made ({id}) could not be revoked: {e}\n  revoke it from a working login: gxctl token revoke {id}",
            "Warning:".yellow()
        ),
    }
}

// ---- auth: login profiles (spec/17-gxctl-auth.md §6) ---------------------------

/// `auth login|logout|status|use|profiles|token|trust|whoami` — the
/// profile generator and manager of 17-gxctl-auth.md §6. The legacy
/// `login`/`logout`/`whoami`/`token` commands above stay as aliases for
/// what they were; this family adds the file of named profiles.
pub async fn auth(client: &ApiClient, args: &[&str]) {
    match args.first().copied().unwrap_or("") {
        "login" => auth_login(client, &args[1..]).await,
        "logout" => auth_logout(client, &args[1..]).await,
        "status" => auth_status(client, &args[1..]).await,
        "use" => auth_use(&args[1..]),
        "profiles" => auth_profiles(&args[1..]),
        "trust" => auth_trust(client, &args[1..]).await,
        "token" | "tokens" => access::token(client, &args[1..]).await,
        "whoami" => access::whoami(client).await,
        _ => usage(
            "Usage: auth login [--url U]… [--profile P] [--directory [ID] [--via PROFILE] | --oidc | --token | --pam-user U] [--connector ID] [--pin sha256/…] [--insecure] [--rebind] [--use] [--name N] [--days N] | logout [--revoke] [--keep-token] | status | use P | profiles [--all] | profiles remove P [--forget-token] | trust list|fetch|remove [--all] | token … | whoami",
        ),
    }
}

/// `auth trust fetch` asks an unverified bootstrap connection what the
/// server says its own fingerprint is, so the TOFU prompt can show whether
/// the certificate we were handed agrees with what the server claims
/// (§5.2): a proxy terminating TLS in front presents its own certificate,
/// the ladder rejects it, and the two numbers disagree. The probe carries
/// no credential — server-info is public information, the answer to be
/// compared before any token exists on that connection.
async fn tofu_verdict(urls: &[String]) -> String {
    let trust = config::Tls {
        insecure: true,
        ..Default::default()
    };
    match ApiClient::tcp_multi(urls, None, Some(&trust), None, None) {
        Ok(c) => match c.server_info().await {
            Ok(v) => match v["fingerprint"].as_str() {
                Some(claim) => {
                    let seen = c.accepted_fingerprint();
                    let same = match (glidex_tls::Trust::normalize_pin(claim), seen.as_deref()) {
                        (Some(c), Some(s)) => glidex_tls::Trust::normalize_pin(s)
                            .is_some_and(|n| n.as_str() == c.as_str()),
                        _ => false,
                    };
                    if same {
                        format!("it matches what we are being handed ({})", claim)
                    } else {
                        format!(
                            "IT DOES NOT MATCH: the server says {claim}, the certificate in front of it is {}",
                            seen.unwrap_or_else(|| "?".into())
                        )
                    }
                }
                None => "the server did not say (an older control plane?)".into(),
            },
            Err(_) => "the server did not answer the unverified probe".into(),
        },
        Err(_) => "the unverified probe could not connect".into(),
    }
}

/// The control plane's own socket: present on a server node only.
const LOCAL_API_SOCKET: &str = "/run/glidex-cp/api.sock";

/// The site's gxctl settings, written by an installer or a packager
/// (spec/17-gxctl-auth.md A16).
const SYSTEM_CONFIG: &str = "/etc/glidex/gxctl.json";

/// `default_url` of the system-wide file; a missing or unreadable file,
/// or one without it, has none. Other keys are ignored.
fn system_default_url(path: &Path) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    v["default_url"]
        .as_str()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(String::from)
}

/// Where a bare `auth login` with no profile goes (A16), and why: this
/// node's control plane, else the site's file, else the build's default.
fn default_target(
    local: bool,
    system: Option<String>,
    built: Option<&str>,
) -> Option<(String, String)> {
    if local {
        return Some((
            client::DEFAULT_URL.to_string(),
            "this node's control plane".into(),
        ));
    }
    if let Some(u) = system {
        return Some((u, format!("the site's default, from {SYSTEM_CONFIG}")));
    }
    built
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(|u| (u.to_string(), "this build's default".into()))
}

/// `want`, or `want-2`, `want-3`, … when another profile has that name:
/// a new target never takes over a profile that dials somewhere else.
fn free_profile_name(cfg: Option<&config::Config>, want: &str) -> String {
    let taken = |n: &str| cfg.is_some_and(|c| c.profiles.contains_key(n));
    if !taken(want) {
        return want.to_string();
    }
    (2..)
        .map(|i| format!("{want}-{i}"))
        .find(|n| !taken(n))
        .unwrap_or_else(|| want.to_string())
}

/// The name `auth login --url` gives a new profile: a host name's first
/// label (`gpu-dev2.example.net` → `gpu-dev2`), or the whole of an address,
/// its dots or colons as dashes (`172.19.36.18` → `172-19-36-18`).
fn profile_name_for(host: &str) -> String {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<std::net::IpAddr>().is_ok() {
        return bare
            .split(['.', ':'])
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("-");
    }
    let n: String = host
        .chars()
        .take_while(|c| matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '-'))
        .collect();
    match n.trim_matches('-') {
        "" => host.to_string(),
        n => n.to_string(),
    }
}

async fn auth_login(session: &ApiClient, args: &[&str]) {
    let mut urls: Vec<String> = flag_values(args, "--url")
        .into_iter()
        .chain(flag_values(args, "--server"))
        .map(|u| (*u).to_string())
        .collect();
    let mut name = flag_value(args, "--profile").map(|s| s.to_string());
    let rebind = has_flag(args, "--rebind");
    let non_interactive = has_flag(args, "--non-interactive") || !std::io::stdin().is_terminal();
    let pin_arg = flag_value(args, "--pin").map(|s| s.to_string());
    let pam_user = flag_value(args, "--pam-user").map(|s| s.to_string());
    // A `--url` no profile dials, saved under its host's name (A13).
    let mut new_target = false;

    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    let known = || {
        cfg.as_ref()
            .map(|c| c.list())
            .unwrap_or_else(|| "no profiles yet".into())
    };

    // §6.1.1 — target and profile: a named profile, the `--url` target, or
    // the profile this run uses (`gxctl --profile P auth login`), else the
    // live current one. With none, the default server (A16); with no
    // default either, ask which server.
    if name.is_none() && urls.is_empty() {
        let in_use = session.profile_name();
        match config::profile_for(&cfg, None, in_use.as_deref()) {
            Some((n, p)) => {
                name = Some(n.clone());
                urls = p.url.clone();
            }
            None => match default_target(
                client::is_socket(Path::new(LOCAL_API_SOCKET)),
                system_default_url(Path::new(SYSTEM_CONFIG)),
                option_env!("GXCTL_DEFAULT_URL"),
            ) {
                // A16: no profile yet, so the local control plane or the
                // site's default server, said out loud and confirmable.
                Some((u, from)) => {
                    println!("No login profile yet; the default server is {u} ({from}).");
                    let u = if non_interactive {
                        u
                    } else {
                        let typed = prompt(&format!("Server [{u}]: "));
                        match typed.trim() {
                            "" => u,
                            t if t.contains("://") => t.to_string(),
                            t => format!("https://{t}"),
                        }
                    };
                    urls = vec![u];
                }
                None => {
                    return usage(&format!(
                        "which server? give --url https://<server> or --profile P; the file knows: {}",
                        known()
                    ));
                }
            },
        }
    }
    let pair: Option<(&String, &config::Profile)> = if let Some(n) = &name {
        match config::profile_of(&cfg, Some(n)) {
            Some(p) => Some(p),
            None if !urls.is_empty() => None, // a new profile, named, dialling the given target
            None => {
                return err(format!(
                    "profile '{n}' does not exist yet and no --url was given; there is nothing to log in to"
                ));
            }
        }
    } else if !urls.is_empty() {
        // `--url` without `--profile`: refresh the profile that already
        // dials exactly this host; anything else is a new profile named
        // for the host and made current (A13).
        match cfg.as_ref().and_then(|c| {
            c.profiles.iter().find(|(_, p)| {
                urls.iter().all(|u| {
                    p.url
                        .iter()
                        .any(|pu| config::url_host(pu) == config::url_host(u))
                })
            })
        }) {
            Some(p) => Some(p),
            None => {
                name = Some(free_profile_name(
                    cfg.as_ref(),
                    &profile_name_for(&config::url_host(&urls[0])),
                ));
                new_target = true;
                None
            }
        }
    } else {
        config::profile_of(&cfg, None)
    };
    let existing = pair.map(|(k, p)| (k.clone(), p.clone()));
    let name = match &name {
        Some(n) => n.clone(),
        None => return err("no profile in effect; pass --profile"),
    };
    if urls.is_empty() {
        urls = match pair {
            Some((_, p)) => p.url.clone(),
            None => {
                return err(format!(
                    "profile '{name}' is new and lists no urls; give --url https://host:8841"
                ));
            }
        };
    }

    // Trust carries over a refresh untouched (§6.2: profile, pins and CA
    // stay); --rebind wipes the pins because a rotating-ca or re-init
    // legitimately changes them, and the TOFU path below re-establishes.
    let mut tls = existing
        .as_ref()
        .map(|(_, p)| p.tls.clone())
        .unwrap_or_default();
    if rebind {
        tls.pins.clear();
        tls.insecure = false;
        tls.i_understand = None;
    }
    if let Some(p) = &pin_arg {
        if glidex_tls::Trust::normalize_pin(p).is_none() {
            return err(format!(
                "{p} is not a fingerprint; gxctl prints them as sha256/AB:CD:… — paste that line"
            ));
        }
        tls.pins = vec![p.clone()];
    }
    let host = config::url_host(&urls[0]);
    if has_flag(args, "--insecure") {
        // The bypass exists only as its typed confirmation (§5.4) — and a
        // confirmation cannot be typed into a pipe: CI passes --pin, or the
        // one-run GLIDEX_TLS_INSECURE=1 for throwaway rigs, never this.
        if non_interactive {
            return err(
                "--insecure needs a typed confirmation and stdin is not a terminal; trust the exact certificate instead: --pin sha256/<fingerprint>",
            );
        }
        println!("{}", "The connection will verify NO certificate: anyone on the path can read your token and everything you send. This is for hardware labs whose switches cannot present a certificate at all.".red().bold());
        let typed = prompt(&format!(
            "type '{host}' to accept unverified TLS for this profile: "
        ));
        if typed.trim() != host {
            return err("confirmation not typed — nothing is saved and nothing is unverified");
        }
        tls.insecure = true;
        tls.i_understand = Some(host.clone());
    }

    // §6.1.2 connect, through the ladder; nothing is authenticated yet, so
    // the token cannot leak on a rejected certificate — there is no token
    // on this connection at all.
    let mut asked = false;
    let mut reached: Option<(ApiClient, Value)> = None;
    // Bounded: the TOFU prompt runs at most once; a second rejection means
    // the fresh pin does not fit and there is nothing left to ask.
    for _ in 0..2 {
        let c = match ApiClient::tcp_multi(&urls, None, Some(&tls), None, None) {
            Ok(c) => c,
            Err(e) => return err(e),
        };
        match c.server_info().await {
            Ok(v) => {
                reached = Some((c, v));
                break;
            }
            Err(e) => match c.rejected_fingerprint() {
                // The server refused us for some reason that is not the
                // certificate (down, refused, timed out): say it plainly.
                None => return err(e),
                Some(fp) => {
                    // The pinned certificate itself, refused for another
                    // reason: it doesn't name the host dialled.
                    let pinned = glidex_tls::Trust::normalize_pin(&fp).is_some_and(|f| {
                        tls.pins
                            .iter()
                            .any(|p| glidex_tls::Trust::normalize_pin(p).as_ref() == Some(&f))
                    });
                    if pinned {
                        return err(format!(
                            "the certificate of {host} is the pinned one (SHA-256 {fp}), but it doesn't name {host}: {e}\n  use a name it was issued for (the host's own name, or one in GLIDEX_UI_HOSTS / the TLS setup), e.g. --url https://<that name>:8841"
                        ));
                    }
                    if !tls.pins.is_empty() && !asked {
                        // §5.3: a pinned certificate that changed is a hard
                        // error — never a re-prompt.
                        return err(format!(
                            "the certificate of {host} is SHA-256 {fp}, which is not among profile '{name}'s pins ({}).\n  the control plane regenerates its certificate only in narrow cases ('cluster rotate-ca', a re-init): confirm the change through a second channel, then\n  gxctl auth login --profile {name} --pin sha256/<new fingerprint> --rebind",
                            tls.pins.join(", ")
                        ));
                    }
                    if asked || pin_arg.is_some() {
                        return err(format!("the pin did not rescue the connection: {e}"));
                    }
                    if non_interactive {
                        // A TTY-less login never silently pins (§5.2): the
                        // operator must have seen the fingerprint somewhere.
                        return err(format!(
                            "{e}\n  if that is the control plane's certificate, trust this exact one:\n  gxctl auth login --profile {name} --url '{}' --pin sha256/{}",
                            urls[0],
                            fp.to_lowercase()
                        ));
                    }
                    let verdict = tofu_verdict(&urls).await;
                    println!("the certificate of {host} is not trusted by this system:");
                    println!("  SHA-256 {fp}   (the control plane prints this line at startup)");
                    println!("  reported by the server as its own: {verdict}");
                    if !verdict.starts_with("it matches") {
                        println!("{}", "  the two do not agree — check with the operator of the other channel before trusting this".red());
                    }
                    if !prompt(&format!(
                        "Trust this exact certificate for profile '{name}'? [y/N]: "
                    ))
                    .to_lowercase()
                    .starts_with('y')
                    {
                        return err(
                            "the certificate was not trusted; nothing was saved and no token was requested",
                        );
                    }
                    tls.pins =
                        vec![glidex_tls::Trust::normalize_pin(&fp).unwrap_or(fp.to_lowercase())];
                    asked = true;
                }
            },
        }
    }
    let (cl, info) = match reached {
        Some(x) => x,
        None => return err(format!("{host} never answered over a trusted connection")),
    };

    // §6.1.3 the cluster binding: the profile answers for one cluster,
    // and this says whether the machine in front does too.
    let claimed = info["cluster_id"].as_str().map(str::to_string);
    let expect = existing.as_ref().and_then(|(_, p)| p.cluster_id.clone());
    if let (Some(want), Some(got)) = (&expect, &claimed) {
        if want != got {
            if !rebind {
                return err(format!(
                    "refusing to log in to a machine that is not the cluster this profile knows: profile '{name}' is bound to cluster {want}, but {} answers for {got}.\n  a machine was repurposed, or the profile is stale.\n  if you mean it: re-run with --rebind",
                    cl.describe()
                ));
            }
            println!("{} rebinding profile '{name}':", "Warning:".yellow());
            println!("   cluster was {want}, now {got}");
            println!(
                "   pins were {} (the server now reports {})",
                if tls.pins.is_empty() {
                    "(none left by --rebind)".into()
                } else {
                    tls.pins.join(", ")
                },
                info["fingerprint"].as_str().unwrap_or("?")
            );
        }
    } else if expect.is_some() && claimed.is_none() && !rebind {
        println!(
            "{} the server does not report a cluster id (pre-cluster or older build); nothing new is bound",
            "Note:".dimmed()
        );
    }

    // §5.5 (A10): TLS ending at a proxy in front of the cluster (a tunnel
    // to the web UI) is inferred here, before any credential is on the
    // connection: a certificate the system store or a CA vouched for that
    // is not the cluster's own. Behind a pin it stays the §5.2 error.
    tls.proxied = match client::proxy_verdict(
        info["fingerprint"].as_str(),
        cl.accepted_fingerprint().as_deref(),
        &tls,
        &cl.describe(),
    ) {
        Ok(p) => p,
        Err(e) => return err(e),
    };
    if tls.proxied {
        if urls.len() > 1 {
            return err(
                "TLS ends at a proxy in front of the cluster, and a proxied profile takes one url: the proxy's; reach the nodes directly with a second profile",
            );
        }
        println!(
            "{} TLS ends at a proxy in front of the cluster, not at the control plane (its certificate is {}, the cluster's {}): whoever runs the proxy sees your token in each request",
            "Note:".yellow(),
            cl.accepted_fingerprint().unwrap_or_default(),
            info["fingerprint"].as_str().unwrap_or("?")
        );
    }
    if has_flag(args, "--oidc") && info["methods"]["oidc"] == json!(false) {
        return err(
            "this control plane has OIDC logins off: set auth.oidc in control-plane.json, or log in with --pam-user / a piped --token",
        );
    }

    // §6.1.4 prove the credential. The token name says which profile minted
    // it, so `auth token list` on the server reads as an audit trail.
    let token_name = flag_value(args, "--name")
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("gxctl@{name}"));
    let device_tag = glidex_tls::hostname().unwrap_or_else(|| "device".to_string());
    let client_tag = format!("gxctl/{}", env!("CARGO_PKG_VERSION"));
    // A directory login (D57) keeps its refresh token in the profile.
    let mut dir_login: Option<config::DirectoryLogin> = None;
    // The `aud` this server's tokens carry: a standalone host has an id of
    // its own (D57); older servers don't say, and then it is the cluster's.
    let audience = info["token_audience"]
        .as_str()
        .filter(|a| !a.is_empty())
        .map(String::from)
        .or_else(|| claimed.clone())
        .unwrap_or_else(|| "local".into());
    let resource = format!("urn:glidex:cluster:{audience}");
    // The id of a token this login mints, revoked if a check fails (A11).
    let mut minted: Option<String> = None;
    // A12: with no credential flag and no saved credential, OIDC when the
    // server has it on; A15: the same when a saved one is refused.
    let oidc_on = info["methods"]["oidc"] == json!(true);
    let interactive = !non_interactive;
    let connector = flag_value(args, "--connector");
    let oidc_login = || async {
        let c = match pick_oidc_connector(&cl, connector, interactive).await {
            Ok(c) => c,
            Err(e) => {
                err(e);
                return None;
            }
        };
        device_login_named(
            &cl,
            &token_name,
            Some(&device_tag),
            Some(&client_tag),
            c.as_deref(),
        )
        .await
    };
    let no_credential = |what: &str| {
        usage(&format!(
            "{what}, and this server has OIDC logins off: log in with {}",
            methods_offered(&info)
        ))
    };
    // The saved credential is being reused (A15 may replace it).
    let mut reused = false;
    let (mut credential, method_hint) = if has_flag(args, "--directory") {
        let dir = flag_value(args, "--directory")
            .filter(|v| !v.starts_with("--"))
            .unwrap_or("local");
        // Another organization's directory (D69): through the profile of
        // its servers, whose certificate is already trusted.
        let via = flag_value(args, "--via");
        if via == Some(name.as_str()) {
            return err("--via names the profile of the directory's servers, not this one");
        }
        match crate::dirlogin::device_login(&cl, dir, &resource, via).await {
            Some(l) => {
                dir_login = Some(l.keep);
                (l.access, "directory")
            }
            None => return,
        }
    } else if has_flag(args, "--oidc") {
        match oidc_login().await {
            Some((t, id)) => {
                minted = Some(id);
                (t, "oidc")
            }
            None => return,
        }
    } else if let Some(user) = &pam_user {
        // The password goes to the prompt, never to argv or the environment;
        // a pipe gets no password prompt at all (§6.1.7) — CI pipes tokens,
        // not passwords.
        if non_interactive {
            return err(
                "--pam-user needs a terminal for the hidden password (CI: pipe an existing token to 'auth login --token' on a trusted rig)",
            );
        }
        let pw = prompt_hidden(&format!("Password for {user}@{host}: "));
        if pw.trim().is_empty() {
            return err("no password given");
        }
        let mut body = json!({ "username": user, "password": pw.trim().to_string(), "token_name": token_name, "device": device_tag, "client": client_tag });
        if let Some(d) = flag_value(args, "--days").and_then(|d| d.parse::<u64>().ok()) {
            body["days"] = json!(d);
        }
        if let Some(c) = flag_value(args, "--connector") {
            body["connector"] = json!(c);
        }
        match cl.send(Method::POST, "/auth/token", Some(&body)).await {
            Ok(r) if r.status.is_success() => {
                let v: Option<login_pb::PasswordTokenResponse> =
                    serde_json::from_slice(&r.body).ok();
                match v.as_ref().and_then(|v| v.issued.as_option()) {
                    Some(i) => {
                        minted = Some(i.token_id.clone());
                        (Zeroizing::new(i.token.clone()), "pam")
                    }
                    None => {
                        err("the control plane returned no token");
                        return;
                    }
                }
            }
            Ok(r) => {
                err(client::render_error(r.status, &r.body, true));
                return;
            }
            Err(e) => {
                err(e);
                return;
            }
        }
    } else if has_flag(args, "--token") {
        // One read from stdin, TTY or not (§6.1.7): scripted logins pipe the
        // token, interactive ones type it hidden.
        let raw = if std::io::stdin().is_terminal() {
            prompt_hidden("Access token (input hidden): ")
        } else {
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            line
        };
        let t = raw.trim();
        if t.is_empty() {
            return err("no token given");
        }
        (Zeroizing::new(t.to_string()), "token")
    } else if let Some(d) = existing.as_ref().and_then(|(_, p)| p.directory.clone()) {
        // A directory login is reused through its refresh token.
        match crate::dirlogin::refresh(&cl, &d).await {
            Ok(l) => {
                dir_login = Some(l.keep);
                (l.access, "directory")
            }
            Err(e) => return err(e),
        }
    } else if let Some((_, p)) = &existing {
        // Silent reuse (§6.1.4): the profile already had a credential and
        // the server just confirmed it answers for the same cluster — a
        // re-login is not a reason to mint a second token.
        match p.credential() {
            Ok(Some(t)) => {
                reused = true;
                (
                    t,
                    p.identity
                        .as_ref()
                        .and_then(|i| i.method.as_deref())
                        .unwrap_or("token"),
                )
            }
            // §3.5: logging in to the implicit localhost keeps working —
            // the legacy token file is that profile's credential, folded in
            // as a copy the moment the profile is written.
            Ok(None)
                if urls
                    .iter()
                    .all(|u| client::is_loopback_host(&config::url_host(u))) =>
            {
                match config::legacy_token() {
                    Ok(Some(t)) => {
                        reused = true;
                        (t, "token")
                    }
                    Ok(None) if oidc_on => match oidc_login().await {
                        Some((t, id)) => {
                            minted = Some(id);
                            (t, "oidc")
                        }
                        None => return,
                    },
                    Ok(None) => {
                        return no_credential(&format!("profile '{name}' has no credential"));
                    }
                    Err(e) => return err(e),
                }
            }
            Ok(None) if oidc_on => match oidc_login().await {
                Some((t, id)) => {
                    minted = Some(id);
                    (t, "oidc")
                }
                None => return,
            },
            Ok(None) => {
                return no_credential(&format!("profile '{name}' has no credential"));
            }
            Err(e) => return err(e),
        }
    } else if oidc_on {
        match oidc_login().await {
            Some((t, id)) => {
                minted = Some(id);
                (t, "oidc")
            }
            None => return,
        }
    } else {
        return no_credential("no credential was given");
    };
    let _ = method_hint;

    // §6.1.5 check it before anything is written — whoami on the answered,
    // verified connection, with the candidate as its only secret.
    cl.set_token(Some(credential.clone()));
    let w = match access::who_am_i_checked(&cl).await {
        Ok(w) => w,
        // A15: a saved credential the server now refuses (expired,
        // revoked) is replaced by an OIDC login, at a terminal only.
        Err((true, e)) if reused && oidc_on && interactive => {
            println!(
                "{} profile '{name}''s saved token was refused ({e}); signing in again",
                "Note:".yellow()
            );
            match oidc_login().await {
                Some((t, id)) => {
                    credential = t;
                    minted = Some(id);
                }
                None => return,
            }
            cl.set_token(Some(credential.clone()));
            match access::who_am_i(&cl).await {
                Ok(w) => w,
                Err(e) => {
                    if let Some(id) = &minted {
                        revoke_minted(&cl, id).await;
                    }
                    return err(format!("the credential was not accepted: {e}"));
                }
            }
        }
        Err((_, e)) => {
            if let Some(id) = &minted {
                revoke_minted(&cl, id).await;
            }
            return err(format!("the credential was not accepted: {e}"));
        }
    };
    if !tls.proxied
        && let (Some(claim), Some(seen)) = (info["fingerprint"].as_str(), cl.accepted_fingerprint())
    {
        let agrees = glidex_tls::Trust::normalize_pin(claim)
            .is_some_and(|c| glidex_tls::Trust::normalize_pin(&seen).is_some_and(|s| s == c));
        if !agrees {
            if let Some(id) = &minted {
                revoke_minted(&cl, id).await;
            }
            return err(format!(
                "the answer came over a connection presenting a different certificate than the server claims as its own (we saw {seen}, the server says {claim}) — something is terminating TLS in front of {}",
                cl.describe()
            ));
        }
    }
    // Display-only metadata, copied from the checked answer (§2.2): the
    // server stamped and sanitized it at creation; gxctl never parses it.
    let token = w.token.as_option();
    let identity = config::Identity {
        method: Some(w.method.clone()).filter(|m| !m.is_empty()),
        user: access::user_name(&w).map(str::to_string),
        token_id: token.map(|t| t.id.clone()),
        token_name: token.map(|t| t.name.clone()),
        logged_in_at: Some(client::now_secs()),
    };
    let who = access::user_name(&w)
        .unwrap_or("service account")
        .to_string();

    // §6.1.6 merge-write the file (never clobber what the callback does
    // not touch); the token goes out of here into the 0600 file only.
    let is_new = existing.is_none();
    let use_now = has_flag(args, "--use");
    let claimed_c = claimed.clone();
    let server_name = info["cluster_name"].as_str().map(str::to_string);
    let urls_w = urls.clone();
    let tls_w = tls.clone();
    let identity_w = identity.clone();
    let dir_login_w = dir_login.clone();
    let secret = credential.as_str().to_string();
    let name_w = name.clone();
    let mut made_current = false;
    if let Err(e) = config::edit(cfg, |c| {
        let mut p = c.profiles.get(&name_w).cloned().unwrap_or_default();
        p.url = urls_w;
        p.cluster_id = claimed_c;
        p.cluster_name = server_name;
        p.tls = tls_w;
        p.token = Some(secret);
        p.directory = dir_login_w;
        // token_command is left exactly as it was: a site-wide helper
        // outranks this stored copy at request time (§2.2), and logging in
        // with a flag does not delete the site's answer.
        p.identity = Some(identity_w);
        if is_new {
            p.added_at = Some(client::now_secs());
        }
        if use_now || new_target || c.current.is_none() {
            // --use, a new target (A13), or being the file's first
            // profile: the next bare invocation finds it (§3.2).
            c.current = Some(name_w.clone());
            made_current = true;
        }
        c.profiles.insert(name_w.clone(), p);
    }) {
        if let Some(id) = &minted {
            revoke_minted(&cl, id).await;
        }
        return err(e);
    }
    let path = config::file().unwrap_or_else(|| PathBuf::from("(nowhere)"));
    println!(
        "{} logged in as {} to {}",
        "OK:".green(),
        who.yellow(),
        cl.describe()
    );
    println!(
        "{} token saved to {} (mode 0600) — profile '{name}', anyone who can read that file can act as {who}",
        "Note:".yellow(),
        path.display()
    );
    if made_current {
        println!("{} profile '{name}' is now current", "Info:".dimmed());
    }
    if session.profile_name().is_some_and(|n| n == name) {
        println!(
            "{} this session keeps the credential it started with; start gxctl again to pick up the saved one",
            "Note:".dimmed()
        );
    }
}

async fn auth_logout(client: &ApiClient, args: &[&str]) {
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    // The profile asked for, else this session's (`gxctl --profile P auth
    // logout`), else the file's current one.
    let session_profile = client.profile_name();
    let want = flag_value(args, "--profile").or(session_profile.as_deref());
    let name = match config::profile_of(&cfg, want) {
        Some((n, _)) => n.clone(),
        None => {
            println!(
                "{}",
                if want.is_some() {
                    format!("no profile '{}' in the file", want.unwrap_or(""))
                } else {
                    "no profile is in effect here (log in first: gxctl auth login --url https://<server>)".into()
                }
            );
            return;
        }
    };
    let token_id = config::profile_of(&cfg, want)
        .and_then(|(_, p)| p.identity.as_ref())
        .and_then(|i| i.token_id.clone());
    let directory_login =
        config::profile_of(&cfg, want).is_some_and(|(_, p)| p.directory.is_some());
    // A directory login has no API token to revoke: its chain is ended at
    // the directory below.
    if has_flag(args, "--revoke") && !directory_login {
        let id = match &token_id {
            Some(id) => id.clone(),
            None => {
                return err(format!(
                    "profile '{name}' has no server-side token id on record — nothing to revoke; the credential can still be struck from the server's side ('token revoke', or the admin)"
                ));
            }
        };
        // The delete is signed as the token itself; the server allows a
        // principal to strike its own token. A failure here aborts the
        // logout: clearing the file while the token lives would hide a
        // working credential, not remove one.
        if let Err(e) = access::revoke_token(client, &id).await {
            return err(format!("the server did not revoke the token: {e}"));
        }
        println!(
            "{} token {id} revoked on {}",
            "OK:".green(),
            client.describe()
        );
    }
    if has_flag(args, "--keep-token") {
        println!(
            "the profile keeps its credential (--keep-token); this session ends with the process"
        );
        return;
    }
    // A directory login ends at the directory too: its refresh token's
    // chain, and the access tokens it gave (D55).
    if let Some(d) = config::profile_of(&cfg, want).and_then(|(_, p)| p.directory.clone()) {
        match crate::dirlogin::revoke(client, &d).await {
            Ok(()) => println!("{} the directory login ended", "OK:".green()),
            Err(e) => println!(
                "{} the directory didn't answer ({e}); the login ends when its refresh token expires",
                "Warning:".yellow()
            ),
        }
    }
    if let Err(e) = config::edit(cfg, |c| {
        if let Some(p) = c.profiles.get_mut(&name) {
            p.token = None;
            p.directory = None;
        }
    }) {
        return err(e);
    }
    println!(
        "{} profile '{name}': credential removed (the target, pins and CA stay)",
        "OK:".green()
    );
}

async fn auth_status(client: &ApiClient, args: &[&str]) {
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    // The one asked for; else the profile this session runs under; else the
    // file's current (§6.2).
    let session = client.profile_name();
    let pair = config::profile_for(&cfg, flag_value(args, "--profile"), session.as_deref());
    let (name, p) = match pair {
        Some(x) => x,
        None => {
            return println!("no profiles yet — log in: gxctl auth login --url https://<server>");
        }
    };
    let current = cfg
        .as_ref()
        .and_then(|c| c.current.as_deref())
        .is_some_and(|c| c == name);
    println!(
        "{} profile '{name}'{}",
        "Profile:".dimmed(),
        if current { " (current)" } else { "" }
    );
    println!("   dials:  {}", p.url.join(", "));
    println!(
        "   cluster: {}",
        match (&p.cluster_name, &p.cluster_id) {
            (Some(n), Some(id)) => format!("{n} ({id})"),
            (None, Some(id)) => id.clone(),
            (Some(n), None) => format!("{n} (never verified)"),
            (None, None) => "never verified".into(),
        }
    );
    let mut trust = p.trust_mode();
    if p.tls.insecure {
        trust.push_str("  — this profile verifies NOTHING (typed confirmation)");
    }
    println!("   trust:  {trust}");
    match &p.identity {
        Some(i) => println!(
            "   token:  {} ({}){}",
            i.token_name.as_deref().unwrap_or("?"),
            i.user.as_deref().or(i.method.as_deref()).unwrap_or("?"),
            i.logged_in_at
                .map(|t| format!(", since {}", format_unix_time(t)))
                .unwrap_or_default()
        ),
        None => println!("   token:  (none — run 'auth login --profile {name}')"),
    }
    if let Some(lu) = &p.last_used {
        println!(
            "   used:   {}{}",
            lu.url.as_deref().unwrap_or("?"),
            lu.at
                .map(|t| format!(" at {}", format_unix_time(t)))
                .unwrap_or_default()
        );
    }
    if !client.is_unix() && client.profile_name().is_some() {
        match client.server_info().await {
            Ok(v) => println!(
                "   server: {} {} reachable (pam {}, oidc {})",
                v["cluster_name"].as_str().unwrap_or("?"),
                v["version"].as_str().unwrap_or("?"),
                if v["methods"]["pam"] == json!(true) {
                    "on"
                } else {
                    "off"
                },
                if v["methods"]["oidc"] == json!(true) {
                    "on"
                } else {
                    "off"
                }
            ),
            Err(e) => println!("   server: not reachable now ({e})"),
        }
    }
}

fn auth_use(args: &[&str]) {
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    if cfg.as_ref().is_none_or(|c| !c.has_any()) {
        return println!(
            "there is no config file yet (log in first: gxctl auth login --url https://<server>)"
        );
    }
    let Some(target) = args.first() else {
        return usage(
            "Usage: auth use <profile|->   ('-' clears the current profile for this user)",
        );
    };
    let target = target.to_string();
    if target == "-" {
        if let Err(e) = config::edit(cfg, |c| c.current = None) {
            return err(e);
        }
        return println!(
            "no profile is current now; gxctl asks for --profile when it needs a target"
        );
    }
    if config::profile_of(&cfg, Some(&target)).is_none() {
        let list = cfg
            .as_ref()
            .map(|c| c.list())
            .unwrap_or_else(|| "none".into());
        return err(format!(
            "unknown profile '{target}'; the file knows: {list}"
        ));
    }
    if let Err(e) = config::edit(cfg, |c| c.current = Some(target.clone())) {
        return err(e);
    }
    println!(
        "{} profile '{target}' is current; bare invocations use its target, trust and token unless --profile says otherwise",
        "OK:".green()
    );
}

fn auth_profiles(args: &[&str]) {
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    if args.first() == Some(&"remove") {
        let Some(name) = args.get(1).filter(|n| !n.starts_with("--")) else {
            return usage("Usage: auth profiles remove <name> [--forget-token]");
        };
        let Some(mut c) = cfg else {
            return err("no config file yet: there is no profile to remove");
        };
        let was_current = c.current.as_deref() == Some(*name);
        if let Err(e) = c.remove_profile(name, has_flag(args, "--forget-token")) {
            return err(e);
        }
        if let Err(e) = config::save(&c) {
            return err(e);
        }
        println!("{} profile '{name}' removed", "OK:".green());
        if was_current {
            println!(
                "{} no profile is current now: gxctl auth use <profile>",
                "Info:".cyan()
            );
        }
        return;
    }
    let Some(c) = cfg.as_ref() else {
        return println!(
            "no config file yet (log in first: gxctl auth login --url https://<server>)"
        );
    };
    if c.profiles.is_empty() {
        return println!(
            "the file exists but holds no profiles (log in: gxctl auth login --url https://<server>)"
        );
    }
    let all = has_flag(args, "--all");
    let current = c.current.as_deref();
    println!(
        "{:<2} {:<16} {:<38} {:<22} TOKEN",
        "", "PROFILE", "TARGET", "TRUST"
    );
    for (n, p) in &c.profiles {
        let is_cur = current.is_some_and(|x| *x == *n);
        if !all && !is_cur {
            continue;
        }
        let mut target = p.url.first().cloned().unwrap_or_else(|| "(no url)".into());
        if p.url.len() > 1 {
            target.push_str(&format!(" (+{})", p.url.len() - 1));
        }
        println!(
            "{:<2} {:<16} {:<38} {:<22} {}",
            if is_cur { "*" } else { "" },
            n,
            target,
            p.trust_mode(),
            p.identity
                .as_ref()
                .and_then(|i| i.token_name.as_deref())
                .unwrap_or("-")
        );
    }
    if !all && c.profiles.len() > 1 {
        println!(
            "{}",
            "run 'auth profiles --all' to see every profile in the file".dimmed()
        );
    }
}

async fn auth_trust(client: &ApiClient, args: &[&str]) {
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => return err(e),
    };
    let session = client.profile_name();
    let want = flag_value(args, "--profile");
    let Some((name, p)) = config::profile_for(&cfg, want, session.as_deref()) else {
        return err("no profile to manage: name one with --profile or log one in");
    };
    let name = name.clone();
    let p = p.clone();
    // `args` starts after `trust`: the subcommand, then a pin.
    let pos = positional(args, &["--profile"]);
    match pos.first().copied().unwrap_or("list") {
        "list" => {
            if p.tls.pins.is_empty() {
                println!("profile '{name}': no pins; the system store and the profile's CA decide");
            }
            for pin in &p.tls.pins {
                println!("  pin {pin}");
            }
            if let Some(f) = &p.tls.ca_file {
                println!("  ca file {}", f.display());
            }
            if p.tls.ca_pem.is_some() {
                println!(
                    "  ca pem (embedded, {} bytes)",
                    p.tls.ca_pem.as_ref().map(|s| s.len()).unwrap_or(0)
                );
            }
            if p.tls.insecure {
                println!(
                    "{}",
                    format!(
                        "  UNVERIFIED — this profile checks nothing, by typed confirmation: {}",
                        p.tls.i_understand.as_deref().unwrap_or("?")
                    )
                    .red()
                );
            }
        }
        "fetch" => {
            // Re-read the published fingerprint without connecting anything
            // else (§5.3): the profile's own trust decides whether the
            // ladder is content, and the server's claim is checked against
            // what we actually saw.
            let cl = match ApiClient::tcp_multi(&p.url, None, Some(&p.tls), None, None) {
                Ok(c) => c,
                Err(e) => return err(e),
            };
            match cl.server_info().await {
                Ok(v) => {
                    let claim = v["fingerprint"]
                        .as_str()
                        .unwrap_or("(the server does not say)");
                    let seen = cl.accepted_fingerprint();
                    let agrees = match (&seen, glidex_tls::Trust::normalize_pin(claim)) {
                        (Some(s), Some(c)) => glidex_tls::Trust::normalize_pin(s)
                            .is_some_and(|n| n.as_str() == c.as_str()),
                        _ => false,
                    };
                    println!("{} {claim}", "server claims:".dimmed());
                    println!("{} {seen:?}", "we were handed:".dimmed());
                    if agrees {
                        let which = glidex_tls::Trust::normalize_pin(claim)
                            .and_then(|c| {
                                p.tls.pins.iter().position(|pin| {
                                    glidex_tls::Trust::normalize_pin(pin)
                                        .is_some_and(|n| n.as_str() == c.as_str())
                                })
                            })
                            .map(|i| format!("pin #{} of the profile matches", i + 1));
                        println!("{}", which.unwrap_or_else(|| "the certificate is trusted (through the system store or the profile's CA)".into()).green());
                    } else {
                        println!("{}", "MISMATCH: what the server claims and what the connection presented are different certificates — a proxy may be terminating TLS here. The control plane regenerates its certificate only in narrow cases (rotate-ca, re-init): confirm with its operator through another channel before trusting this".red().bold());
                    }
                }
                Err(e) => err(format!(
                    "the profile's trust refused or could not reach the server: {e}"
                )),
            }
        }
        "remove" => {
            if has_flag(args, "--all") {
                let mut what = format!("{} pin(s)", p.tls.pins.len());
                if p.tls.ca_file.is_some() || p.tls.ca_pem.is_some() {
                    what.push_str(" and the CA additions");
                }
                if p.tls.insecure {
                    what.push_str(" and the unverified bypass");
                }
                if !std::io::stdin().is_terminal() && !has_flag(args, "--yes") {
                    return err(
                        "--all clears everything the profile adds to trust; confirm interactively or pass --yes",
                    );
                }
                if std::io::stdin().is_terminal()
                    && !prompt(&format!("Remove {what} from profile '{name}'? [y/N]: "))
                        .to_lowercase()
                        .starts_with('y')
                {
                    return;
                }
                if let Err(e) = config::edit(cfg, |c| {
                    if let Some(pf) = c.profiles.get_mut(&name) {
                        pf.tls.pins.clear();
                        pf.tls.ca_file = None;
                        pf.tls.ca_pem = None;
                        pf.tls.insecure = false;
                        pf.tls.i_understand = None;
                    }
                }) {
                    return err(e);
                }
                println!(
                    "{} profile '{name}': trust is the system store alone again",
                    "OK:".green()
                );
            } else if let Some(pin) = pos.get(1) {
                let want = glidex_tls::Trust::normalize_pin(pin);
                let Some(want) = want else {
                    return err(format!(
                        "{pin} is not a fingerprint (sha256/<64 hex>, as gxctl prints it)"
                    ));
                };
                let mut gone = false;
                if let Err(e) = config::edit(cfg, |c| {
                    if let Some(pf) = c.profiles.get_mut(&name) {
                        let before = pf.tls.pins.len();
                        pf.tls.pins.retain(|x| {
                            glidex_tls::Trust::normalize_pin(x)
                                .is_none_or(|n| n.as_str() != want.as_str())
                        });
                        gone = pf.tls.pins.len() != before;
                    }
                }) {
                    return err(e);
                }
                println!(
                    "{}",
                    if gone {
                        format!("{} pin removed from profile '{name}'", "OK:".green())
                    } else {
                        format!("profile '{name}' had no such pin")
                    }
                );
            } else {
                usage("Usage: auth trust remove <sha256/pin> | auth trust remove --all [--yes]")
            }
        }
        _ => usage("Usage: auth trust list | fetch | remove <sha256/pin> | remove --all [--yes]"),
    }
}

pub async fn logout(client: &ApiClient, args: &[&str]) {
    if client.is_unix() {
        println!(
            "{} Nothing to log out of on the local socket.",
            "Info:".cyan()
        );
        return;
    }
    if has_flag(args, "--revoke") && client.has_token() {
        match access::who_am_i(client).await {
            Ok(w) => match w.token.as_option().map(|t| t.id.as_str()) {
                Some(id) => match access::revoke_token(client, id).await {
                    Ok(()) => println!("{} token {} revoked", "OK:".green(), id),
                    Err(e) => err(e),
                },
                None => err("the current credential is not a token"),
            },
            Err(e) => err(e),
        }
    }
    client.set_token(None);
    match client::token_path().map(|p| (client::delete_token_file(&p), p)) {
        Some((Ok(true), p)) => println!("{} deleted {}", "OK:".green(), p.display()),
        Some((Ok(false), _)) => println!("No saved token."),
        Some((Err(e), _)) => err(e),
        None => {}
    }
    if std::env::var_os("GLIDEX_TOKEN").is_some() {
        println!(
            "{} GLIDEX_TOKEN is still set in your environment.",
            "Note:".dimmed()
        );
    }
    if !has_flag(args, "--revoke") {
        println!(
            "{} The token stays valid until it expires; 'logout --revoke' or 'token revoke <id>' ends it now.",
            "Note:".dimmed()
        );
    }
}

pub fn ui() {
    let url = std::env::var("GLIDEX_UI_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "https://localhost:5173".into());
    println!("Web UI: {}", url.cyan());
    println!(
        "{} Log in there with your account (PAM or OIDC, whatever the site enables).",
        "Note:".dimmed()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_token_whose_login_failed_is_revoked_with_itself_over_rest() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        let cl = ApiClient::tcp_multi(
            &[format!("http://127.0.0.1:{port}")],
            Some(Zeroizing::new("gxt_minted".into())),
            None,
            None,
            None,
        )
        .unwrap();
        revoke_minted(&cl, "tok-1").await;
        let req = seen.await.unwrap();
        // REST, not an RPC: the RPC may be what the relay refused.
        assert!(req.starts_with("DELETE /tokens/tok-1 "), "{req}");
        assert!(
            req.to_ascii_lowercase()
                .contains("authorization: bearer gxt_minted"),
            "the minted token revokes itself"
        );
    }

    #[test]
    fn a_device_start_keeps_the_idps_expiry_from_the_protos_json() {
        // As the control plane answers: 64-bit numbers as strings.
        let start: login_pb::StartDeviceResponse = serde_json::from_value(json!({
            "device_code": "d", "user_code": "ABC-DEF-GHI",
            "verification_uri": "https://idp.example/device",
            "interval": "5", "expires_in": "1800",
        }))
        .unwrap();
        assert_eq!((start.interval, start.expires_in), (5, 1800));
        assert_eq!(start.user_code, "ABC-DEF-GHI");
    }

    #[test]
    fn new_profiles_are_named_for_their_host() {
        assert_eq!(profile_name_for("node-a.example.net"), "node-a");
        assert_eq!(profile_name_for("node-b"), "node-b");
        // An address is named whole, not cut at its first dot.
        assert_eq!(profile_name_for("192.0.2.18"), "192-0-2-18");
        assert_eq!(profile_name_for("[fd00::1]"), "fd00-1");
        assert_eq!(profile_name_for("fd00::1"), "fd00-1");
    }

    #[test]
    fn the_oidc_connector_is_the_only_one_or_asked_for() {
        let c = |id: &str, name: &str| (id.to_string(), name.to_string());
        let never = |_: &str| -> String { panic!("asked with one connector") };
        assert_eq!(choose_connector(&[], true, never), Ok(None));
        assert_eq!(
            choose_connector(&[c("google", "Google")], false, never),
            Ok(Some("google".into()))
        );
        let two = [c("google", "Google"), c("okta", "")];
        // No terminal: refuse, naming them and the flag.
        let e = choose_connector(&two, false, never).unwrap_err();
        assert!(
            e.contains("Google (google), okta") && e.contains("--connector"),
            "{e}"
        );
        // At a terminal: a number, an id, or Enter for the first.
        assert_eq!(
            choose_connector(&two, true, |_| "2\n".into()),
            Ok(Some("okta".into()))
        );
        assert_eq!(
            choose_connector(&two, true, |_| "okta".into()),
            Ok(Some("okta".into()))
        );
        assert_eq!(
            choose_connector(&two, true, |_| "\n".into()),
            Ok(Some("google".into()))
        );
        assert!(choose_connector(&two, true, |_| "3".into()).is_err());
    }

    #[test]
    fn with_oidc_off_the_hint_names_what_the_server_offers() {
        let pam = json!({ "methods": { "pam": true, "oidc": false } });
        assert_eq!(
            methods_offered(&pam),
            "--pam-user USER or --token (piped or prompted)"
        );
        let bare = json!({ "methods": { "oidc": false } });
        assert_eq!(methods_offered(&bare), "--token (piped or prompted)");
    }

    #[test]
    fn a_bare_login_goes_to_the_local_then_the_sites_then_the_builds_server() {
        let site = Some("https://glidex.example.com/api".to_string());
        let built = Some("https://built.example.com/api");
        let (u, from) = default_target(true, site.clone(), built).unwrap();
        assert_eq!(u, "https://localhost:8841");
        assert!(from.contains("this node"), "{from}");
        let (u, from) = default_target(false, site, built).unwrap();
        assert_eq!(u, "https://glidex.example.com/api");
        assert!(from.contains("/etc/glidex/gxctl.json"), "{from}");
        let (u, _) = default_target(false, None, built).unwrap();
        assert_eq!(u, "https://built.example.com/api");
        assert_eq!(default_target(false, None, Some(" ")), None);
        assert_eq!(default_target(false, None, None), None);
    }

    #[test]
    fn the_site_file_gives_only_its_default_url() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("gxctl.json");
        assert_eq!(system_default_url(&f), None);
        std::fs::write(
            &f,
            "{\"default_url\":\"https://glidex.example.com/api\",\"later\":1}\n",
        )
        .unwrap();
        assert_eq!(
            system_default_url(&f).as_deref(),
            Some("https://glidex.example.com/api")
        );
        std::fs::write(&f, "{\"default_url\":\"\"}").unwrap();
        assert_eq!(system_default_url(&f), None);
        std::fs::write(&f, "not json").unwrap();
        assert_eq!(system_default_url(&f), None);
    }

    #[test]
    fn a_new_target_never_takes_another_profiles_name() {
        assert_eq!(free_profile_name(None, "node-a"), "node-a");
        let mut c = config::Config::default();
        c.profiles.insert("node-a".into(), Default::default());
        c.profiles.insert("node-a-2".into(), Default::default());
        assert_eq!(free_profile_name(Some(&c), "node-a"), "node-a-3");
        assert_eq!(free_profile_name(Some(&c), "node-b"), "node-b");
    }

    #[test]
    fn positional_arguments_skip_flags_and_their_values() {
        assert_eq!(
            positional(
                &["ci", "--days", "7", "--service-account", "--role", "viewer"],
                &["--days", "--role"]
            ),
            vec!["ci"]
        );
        assert_eq!(
            positional(&["--project", "lab", "net1"], &["--project"]),
            vec!["net1"]
        );
    }
}
