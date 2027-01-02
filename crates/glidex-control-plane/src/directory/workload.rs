//! Workload identity tokens for VMs (spec/29-workload-identity.md §4.2).
//!
//! A VM's identity token is a JWT signed with its directory's keys
//! (19-tenancy.md D53): `sub` is a SPIFFE ID in the directory's trust domain
//! (W9, W13), `aud` what the guest asked for (W7), glidex's own claims under
//! `glidex`. It grants nothing in glidex by itself (W4): it is typed `JWT`,
//! never `at+jwt`, so no API accepts it as a bearer token (`api::op`).

use serde_json::{Value, json};

/// The JOSE `typ` of an identity token (JWT-SVIDs allow `JWT`).
pub const TYP: &str = "JWT";
/// A VM's glidex tokens are federated tokens (19-tenancy.md D48) whose
/// `federation` is `vm:<tenant id>`: federation ids are `[a-z0-9-]`, so no
/// federation is ever named so (W6).
pub const VM_ORIGIN: &str = "vm:";
/// The federation name `POST /auth/exchange` takes for a VM's own identity
/// token, `<tenant>/vm` (§5); no federation may be called this.
pub const VM_FEDERATION: &str = "vm";
/// A VM's glidex token's lifetime (W6, W8).
pub const GLIDEX_TOKEN_TTL_SECS: u64 = 900;
/// Lifetimes (W8, §4.4).
pub const DEFAULT_TTL_SECS: u64 = 900;
pub const MIN_TTL_SECS: u64 = 600;
pub const MAX_TTL_SECS: u64 = 3_600;

/// The shortest a fork's tokens may live, when its checkpoint asked for
/// short ones (spec/33-agent-sandboxes.md D30).
pub const FORK_MIN_TTL_SECS: u64 = 300;

/// The lifetime for a VM's request, its tokens capped at `cap` seconds
/// (a fork's `token_ttl`, D30): the floor is then 5 min, not 10.
pub fn vm_ttl(requested: Option<u64>, cap: Option<u64>) -> Result<u64, String> {
    let Some(cap) = cap else {
        return ttl(requested);
    };
    match requested {
        None => Ok(DEFAULT_TTL_SECS.min(cap)),
        Some(t) if (FORK_MIN_TTL_SECS..=MAX_TTL_SECS).contains(&t) => Ok(t.min(cap)),
        Some(t) => Err(format!(
            "ttl {t} s is outside {FORK_MIN_TTL_SECS}..={MAX_TTL_SECS}"
        )),
    }
}

/// The lifetime for a request: the default, or what was asked for if it is
/// within bounds.
pub fn ttl(requested: Option<u64>) -> Result<u64, String> {
    match requested {
        None => Ok(DEFAULT_TTL_SECS),
        Some(t) if (MIN_TTL_SECS..=MAX_TTL_SECS).contains(&t) => Ok(t),
        Some(t) => Err(format!(
            "ttl {t} s is outside {MIN_TTL_SECS}..={MAX_TTL_SECS}"
        )),
    }
}

/// A SPIFFE trust domain name: lowercase letters, digits, `.`, `-` and `_`,
/// at most 255 characters, no path (SPIFFE ID §2.1).
pub fn valid_trust_domain(td: &str) -> bool {
    !td.is_empty()
        && td.len() <= 255
        && !td.starts_with('.')
        && !td.ends_with('.')
        && td
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'))
}

/// A directory's trust domain unless one was chosen (W13):
/// `<directory>.<issuer host>`. `None` when the issuer has no host.
pub fn default_trust_domain(issuer: &str, directory: &str) -> Option<String> {
    let host = url::Url::parse(issuer)
        .ok()?
        .host_str()?
        .to_ascii_lowercase();
    let td = format!("{directory}.{}", host.trim_end_matches('.'));
    valid_trust_domain(&td).then_some(td)
}

/// Who a token is about. Tenant slugs and project names are `[a-z0-9-]`
/// and never change, so they are safe as SPIFFE path segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmIdentity {
    /// The tenant's slug.
    pub tenant: String,
    /// The project's name.
    pub project: String,
    pub vm_id: String,
    pub vm_name: String,
    /// The cluster running the VM.
    pub cluster: String,
    /// The VM's service account, once VMs have one (W5).
    pub service_account: Option<String>,
}

/// `spiffe://<trust domain>/tenant/<t>/project/<p>/vm/<id>` (W9).
pub fn spiffe_id(trust_domain: &str, id: &VmIdentity) -> String {
    format!(
        "spiffe://{trust_domain}/tenant/{}/project/{}/vm/{}",
        id.tenant, id.project, id.vm_id
    )
}

/// The claims of an identity token, without `iss` (the signer sets it).
pub fn identity_claims(
    trust_domain: &str,
    id: &VmIdentity,
    audience: &str,
    now: u64,
    ttl_secs: u64,
    jti: &str,
) -> Value {
    let mut glidex = json!({
        "tenant": id.tenant,
        "project": id.project,
        "vm": { "id": id.vm_id, "name": id.vm_name },
        "cluster": id.cluster,
    });
    if let Some(sa) = &id.service_account {
        glidex["service_account"] = sa.clone().into();
    }
    json!({
        "sub": spiffe_id(trust_domain, id),
        "aud": audience,
        "iat": now,
        "nbf": now,
        "exp": now + ttl_secs,
        "jti": jti,
        "glidex": glidex,
    })
}

/// What an audience may be: non-empty printable text, at most 512 bytes.
pub fn valid_audience(aud: &str) -> bool {
    !aud.is_empty() && aud.len() <= 512 && !aud.chars().any(char::is_control)
}

/// The prefix of a VM's user name in Kubernetes, and of its groups (W20).
pub const KUBERNETES_PREFIX: &str = "glidex:";

/// What a Kubernetes API server needs to trust a directory's VM identity
/// tokens (spec/29-workload-identity.md W19-W21), as YAML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KubernetesAuthentication {
    /// An `AuthenticationConfiguration` with the directory's `jwt` entry.
    pub authentication_configuration: String,
    /// A `RoleBinding` of the project's group to `view`.
    pub role_binding: String,
}

/// A slug as tenants and projects have them: what the binding's names may
/// carry unquoted.
fn kubernetes_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The authenticator's entry and an example binding for `issuer` with
/// `trust_domain` (W20, W21). `ca` is the issuer's CA certificate, PEM,
/// when the API server needs one; `project` is `(tenant, project)` for the
/// binding, or placeholders.
pub fn kubernetes_authentication(
    issuer: &str,
    trust_domain: &str,
    audience: &str,
    ca: Option<&str>,
    project: Option<(&str, &str)>,
) -> Result<KubernetesAuthentication, String> {
    if !valid_audience(audience) {
        return Err(
            "audience: give the audience guests ask for, such as the API server's URL".into(),
        );
    }
    if !valid_trust_domain(trust_domain) {
        return Err(format!(
            "the directory's trust domain {trust_domain:?} isn't valid"
        ));
    }
    let q = |s: &str| serde_json::to_string(s).expect("a string serializes");
    let mut issuer_yaml = format!(
        "  - issuer:\n      url: {}\n      audiences:\n        - {}\n",
        q(issuer),
        q(audience)
    );
    if let Some(ca) = ca.map(str::trim).filter(|c| !c.is_empty()) {
        if !ca.starts_with("-----BEGIN CERTIFICATE-----") {
            return Err("certificate_authority: give the issuer's CA certificate, PEM".into());
        }
        issuer_yaml.push_str("      certificateAuthority: |\n");
        for line in ca.lines() {
            issuer_yaml.push_str("        ");
            issuer_yaml.push_str(line.trim_end());
            issuer_yaml.push('\n');
        }
    }
    let p = KUBERNETES_PREFIX;
    let authentication_configuration = format!(
        "apiVersion: apiserver.config.k8s.io/v1\n\
         kind: AuthenticationConfiguration\n\
         jwt:\n\
         {issuer_yaml}\
         \x20   claimValidationRules:\n\
         \x20     - expression: {rule}\n\
         \x20       message: {msg}\n\
         \x20   claimMappings:\n\
         \x20     username:\n\
         \x20       expression: {user}\n\
         \x20     groups:\n\
         \x20       expression: {groups}\n\
         \x20     uid:\n\
         \x20       expression: \"claims.sub\"\n",
        rule = q(&format!(
            "claims.sub.startsWith('spiffe://{trust_domain}/')"
        )),
        msg = q("not a VM of this glidex directory"),
        user = q(&format!("'{p}' + claims.sub")),
        groups = q(&format!(
            "['{p}tenant:' + claims.glidex.tenant, '{p}project:' + claims.glidex.tenant + '/' + claims.glidex.project]"
        )),
    );
    let (tenant, proj) = match project {
        Some((t, pr)) => {
            if !kubernetes_slug(t) || !kubernetes_slug(pr) {
                return Err("tenant and project: give their slugs".into());
            }
            (t.to_string(), pr.to_string())
        }
        None => ("<tenant>".into(), "<project>".into()),
    };
    let role_binding = format!(
        "apiVersion: rbac.authorization.k8s.io/v1\n\
         kind: RoleBinding\n\
         metadata:\n\
         \x20 name: {name}\n\
         \x20 namespace: <namespace>\n\
         subjects:\n\
         \x20 - kind: Group\n\
         \x20   apiGroup: rbac.authorization.k8s.io\n\
         \x20   name: {group}\n\
         roleRef:\n\
         \x20 kind: ClusterRole\n\
         \x20 apiGroup: rbac.authorization.k8s.io\n\
         \x20 name: view\n",
        name = q(&format!("glidex-{tenant}-{proj}")),
        group = q(&format!("{p}project:{tenant}/{proj}")),
    );
    Ok(KubernetesAuthentication {
        authentication_configuration,
        role_binding,
    })
}

/// A Vault or OpenBao JWT auth role for one project's VMs (W24, W25).
#[derive(Debug, Clone, Copy, Default)]
pub struct VaultRole<'a> {
    /// The audience guests ask for.
    pub audience: &'a str,
    /// The project's tenant and slug; both required.
    pub tenant: &'a str,
    pub project: &'a str,
    /// The role's name; `<tenant>-<project>` when empty.
    pub name: &'a str,
    /// Comma-separated policies; the role's name when empty.
    pub policies: &'a str,
}

/// What a Vault JWT auth mount needs, as JSON request bodies (W25).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultAuthentication {
    /// For `write auth/<mount>/config`.
    pub config: String,
    pub role_name: String,
    /// For `write auth/<mount>/role/<role_name>`.
    pub role: String,
}

/// A Vault role or policy name we print unquoted into a path and a command:
/// letters, digits, `-`, `_` and `.`.
fn vault_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The mount's configuration for `issuer`, reading its keys by discovery
/// (W23; `ca` the issuer's CA certificate, PEM, when Vault needs one), and
/// `r`, a role admitting only that project's VMs, each its own entity
/// alias (W24).
pub fn vault_authentication(
    issuer: &str,
    r: &VaultRole<'_>,
    ca: Option<&str>,
) -> Result<VaultAuthentication, String> {
    if !valid_audience(r.audience) {
        return Err("audience: give the audience guests ask for, such as vault.example.com".into());
    }
    if !kubernetes_slug(r.tenant) || !kubernetes_slug(r.project) {
        return Err("tenant and project: give the slugs of the project whose VMs log in".into());
    }
    let role_name = match r.name {
        "" => format!("{}-{}", r.tenant, r.project),
        n if vault_name(n) => n.to_string(),
        _ => return Err("role: letters, digits, '-', '_' and '.' only".into()),
    };
    let policies: Vec<&str> = match r.policies {
        "" => vec![role_name.as_str()],
        ps => ps.split(',').map(str::trim).collect(),
    };
    if !policies.iter().all(|p| vault_name(p)) {
        return Err("policies: comma-separated names of letters, digits, '-', '_' and '.'".into());
    }
    let mut config = json!({
        "oidc_discovery_url": issuer,
        "bound_issuer": issuer,
    });
    if let Some(ca) = ca.map(str::trim).filter(|c| !c.is_empty()) {
        if !ca.starts_with("-----BEGIN CERTIFICATE-----") {
            return Err("certificate_authority: give the issuer's CA certificate, PEM".into());
        }
        config["oidc_discovery_ca_pem"] = Value::String(format!("{ca}\n"));
    }
    let role = json!({
        "role_type": "jwt",
        "user_claim": "sub",
        "bound_audiences": [r.audience],
        "bound_claims_type": "string",
        "bound_claims": {
            "/glidex/tenant": r.tenant,
            "/glidex/project": r.project,
        },
        "claim_mappings": {
            "/glidex/tenant": "tenant",
            "/glidex/project": "project",
            "/glidex/vm/name": "vm_name",
        },
        "token_policies": policies,
        "token_ttl": DEFAULT_TTL_SECS,
    });
    let pretty = |v: &Value| serde_json::to_string_pretty(v).expect("JSON serializes");
    Ok(VaultAuthentication {
        config: pretty(&config),
        role_name,
        role: pretty(&role),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vm() -> VmIdentity {
        VmIdentity {
            tenant: "acme".into(),
            project: "web".into(),
            vm_id: "6f1c0000-0000-4000-8000-000000000001".into(),
            vm_name: "web-1".into(),
            cluster: "standalone-x".into(),
            service_account: None,
        }
    }

    #[test]
    fn lifetimes() {
        assert_eq!(ttl(None), Ok(900));
        assert_eq!(ttl(Some(600)), Ok(600));
        assert_eq!(ttl(Some(3_600)), Ok(3_600));
        assert!(ttl(Some(599)).is_err());
        assert!(ttl(Some(3_601)).is_err());
    }

    #[test]
    fn a_forks_lifetimes_are_capped_and_may_be_shorter() {
        // D30: a fork of a checkpoint with `token_ttl` 300.
        assert_eq!(vm_ttl(None, Some(300)), Ok(300));
        assert_eq!(vm_ttl(Some(3_600), Some(300)), Ok(300));
        assert_eq!(vm_ttl(Some(300), Some(1_200)), Ok(300));
        assert_eq!(vm_ttl(None, Some(1_200)), Ok(900));
        assert!(vm_ttl(Some(299), Some(300)).is_err());
        // Other VMs keep the 10-minute floor.
        assert_eq!(vm_ttl(None, None), Ok(900));
        assert!(vm_ttl(Some(300), None).is_err());
    }

    #[test]
    fn trust_domains() {
        assert_eq!(
            default_trust_domain("https://glidex.example.org/d/local", "local").as_deref(),
            Some("local.glidex.example.org")
        );
        assert_eq!(
            default_trust_domain("https://Host.Example:8443/d/acme", "acme").as_deref(),
            Some("acme.host.example")
        );
        assert_eq!(default_trust_domain("not a url", "local"), None);
        for ok in ["acme.com", "glidex.acme.internal", "a_b-c.d"] {
            assert!(valid_trust_domain(ok), "{ok}");
        }
        for bad in [
            "",
            "Acme.com",
            "acme.com/x",
            ".acme",
            "acme.",
            "a b",
            "spiffe://x",
        ] {
            assert!(!valid_trust_domain(bad), "{bad}");
        }
    }

    #[test]
    fn claims() {
        let c = identity_claims(
            "local.g.example",
            &vm(),
            "sts.amazonaws.com",
            1_000,
            900,
            "j1",
        );
        assert_eq!(
            c["sub"],
            "spiffe://local.g.example/tenant/acme/project/web/vm/6f1c0000-0000-4000-8000-000000000001"
        );
        assert_eq!(c["aud"], "sts.amazonaws.com");
        assert_eq!(c["exp"], 1_900);
        assert_eq!(c["nbf"], 1_000);
        assert_eq!(c["glidex"]["vm"]["name"], "web-1");
        assert_eq!(c["glidex"]["cluster"], "standalone-x");
        assert!(c["glidex"].get("service_account").is_none());
        assert!(c.get("iss").is_none(), "the signer sets iss");
        let mut with_sa = vm();
        with_sa.service_account = Some("tok-1".into());
        let c = identity_claims("t", &with_sa, "a", 0, 600, "j");
        assert_eq!(c["glidex"]["service_account"], "tok-1");
    }

    #[test]
    fn audiences() {
        assert!(valid_audience("sts.amazonaws.com"));
        assert!(valid_audience("https://vault.example/v1/auth/jwt"));
        assert!(!valid_audience(""));
        assert!(!valid_audience("a\nb"));
        assert!(!valid_audience(&"a".repeat(513)));
    }

    /// W20, W21: the entry names the issuer and audience, maps the user
    /// and groups, and accepts only this trust domain's VMs.
    #[test]
    fn the_kubernetes_entry_maps_a_vm_to_its_user_and_groups() {
        let k = kubernetes_authentication(
            "https://glidex.example.org/d/local",
            "local.glidex.example.org",
            "https://k8s.example.org:6443",
            None,
            Some(("acme", "web")),
        )
        .unwrap();
        let c = &k.authentication_configuration;
        assert!(c.starts_with("apiVersion: apiserver.config.k8s.io/v1\nkind: AuthenticationConfiguration\njwt:\n  - issuer:\n"), "{c}");
        assert!(
            c.contains("      url: \"https://glidex.example.org/d/local\"\n"),
            "{c}"
        );
        assert!(
            c.contains("        - \"https://k8s.example.org:6443\"\n"),
            "{c}"
        );
        assert!(
            c.contains("claims.sub.startsWith('spiffe://local.glidex.example.org/')"),
            "{c}"
        );
        assert!(c.contains("expression: \"'glidex:' + claims.sub\""), "{c}");
        assert!(
            c.contains("'glidex:project:' + claims.glidex.tenant + '/' + claims.glidex.project"),
            "{c}"
        );
        assert!(!c.contains("certificateAuthority"), "{c}");
        assert!(
            k.role_binding.contains("name: \"glidex:project:acme/web\""),
            "{}",
            k.role_binding
        );
        assert!(
            k.role_binding.contains("name: \"glidex-acme-web\""),
            "{}",
            k.role_binding
        );

        // Placeholders without a project; the CA indented under its key.
        let ca = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
        let k = kubernetes_authentication(
            "https://glidex.example.org/d/local",
            "local.glidex.example.org",
            "kubernetes",
            Some(ca),
            None,
        )
        .unwrap();
        assert!(
            k.authentication_configuration.contains(
                "      certificateAuthority: |\n        -----BEGIN CERTIFICATE-----\n        MIIB\n        -----END CERTIFICATE-----\n    claimValidationRules:"
            ),
            "{}",
            k.authentication_configuration
        );
        assert!(k.role_binding.contains("glidex:project:<tenant>/<project>"));

        // Refused: no audience, a CA that isn't PEM, a project that isn't a slug.
        let iss = "https://glidex.example.org/d/local";
        let td = "local.glidex.example.org";
        assert!(kubernetes_authentication(iss, td, "", None, None).is_err());
        assert!(kubernetes_authentication(iss, td, "a", Some("not pem"), None).is_err());
        assert!(kubernetes_authentication(iss, td, "a", None, Some(("Acme", "web"))).is_err());
        assert!(kubernetes_authentication(iss, td, "a", None, Some(("acme", "we b"))).is_err());
        // An audience with quotes stays one YAML string.
        let k = kubernetes_authentication(iss, td, "a\"b", None, None).unwrap();
        assert!(k.authentication_configuration.contains("- \"a\\\"b\"\n"));
    }

    /// W23-W25: the mount reads the issuer's keys by discovery; the role
    /// admits one project's VMs, each its own alias, and maps their names.
    #[test]
    fn the_vault_role_admits_one_projects_vms() {
        let iss = "https://glidex.example.org/d/local";
        let r = VaultRole {
            audience: "vault.example.org",
            tenant: "acme",
            project: "web",
            ..Default::default()
        };
        let v = vault_authentication(iss, &r, None).unwrap();
        let c: Value = serde_json::from_str(&v.config).unwrap();
        assert_eq!(c, json!({ "oidc_discovery_url": iss, "bound_issuer": iss }));
        assert_eq!(v.role_name, "acme-web");
        let role: Value = serde_json::from_str(&v.role).unwrap();
        assert_eq!(role["role_type"], "jwt");
        assert_eq!(role["user_claim"], "sub");
        assert_eq!(role["bound_audiences"], json!(["vault.example.org"]));
        assert_eq!(
            role["bound_claims"],
            json!({ "/glidex/tenant": "acme", "/glidex/project": "web" })
        );
        assert_eq!(role["claim_mappings"]["/glidex/vm/name"], "vm_name");
        assert_eq!(role["token_policies"], json!(["acme-web"]));
        assert_eq!(role["token_ttl"], 900);

        // A name, policies and the CA, which ends in a newline as PEM does.
        let ca = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----";
        let r2 = VaultRole {
            name: "web.prod",
            policies: "web-read, shared",
            ..r
        };
        let v = vault_authentication(iss, &r2, Some(ca)).unwrap();
        let c: Value = serde_json::from_str(&v.config).unwrap();
        assert_eq!(c["oidc_discovery_ca_pem"], format!("{ca}\n"));
        assert_eq!(v.role_name, "web.prod");
        let role: Value = serde_json::from_str(&v.role).unwrap();
        assert_eq!(role["token_policies"], json!(["web-read", "shared"]));

        // Refused: no audience, no project, a bad name or policy, a CA
        // that isn't PEM.
        let bad = |r: VaultRole<'_>, ca: Option<&str>| vault_authentication(iss, &r, ca).is_err();
        assert!(bad(VaultRole { audience: "", ..r }, None));
        assert!(bad(VaultRole { project: "", ..r }, None));
        assert!(bad(
            VaultRole {
                tenant: "Acme",
                ..r
            },
            None
        ));
        assert!(bad(VaultRole { name: "a/b", ..r }, None));
        assert!(bad(
            VaultRole {
                policies: "a,,b",
                ..r
            },
            None
        ));
        assert!(bad(
            VaultRole {
                policies: "a b",
                ..r
            },
            None
        ));
        assert!(bad(r, Some("not pem")));
    }
}
