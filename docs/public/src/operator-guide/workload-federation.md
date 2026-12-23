# Workload federation

A **workload federation** lets CI jobs and other workloads call Glidex
without a stored secret. The workload gets a signed token (a JWT) from
its own platform, such as GitHub Actions, GitLab CI or a Kubernetes
cluster, and exchanges it at `POST /auth/exchange` for a short-lived
Glidex token. That token acts as one of the tenant's
[service accounts](authentication.md#access-tokens).

The reverse, glidex VMs signing in to a Kubernetes API with their
identity tokens, is in [VMs in Kubernetes](kubernetes.md).

A federation belongs to one tenant. It names:

- the **issuer** it trusts, and the **audience** the workload asks for;
- **rules**, in order: the exact claims a token must carry, and the
  service account a matching token acts as.

There is nothing to rotate on the CI side: no Glidex token is kept in
the CI system's secrets.

## Who manages them

| Action | Who |
|---|---|
| `readTenantFederations` | `tenant-auditor`, `tenant-admin` of the tenant; `directory-auditor`, `directory-admin` |
| `manageTenantFederations` | `tenant-admin` of the tenant, `directory-admin`; with a recent login (see [Sessions and re-authentication](authentication.md#sessions-and-re-authentication)) |

Trusting an issuer gives its jobs a service account's rights in the
tenant: treat it like handing out that service account's token.

In the web UI, a tenant's page has a **Workload federation** card (for
those who may read the tenant's federations): it lists them, and tenant
administrators can **Add federation**, **Enable** or **Disable** one,
**Delete** it, and copy a ready-made exchange snippet. `gxctl` and the
[API](../api/rest.md#tenants-and-login-connectors) do the same.

## Setting one up

1. Make a service account in the project the jobs work in, with only
   the role they need (see [Access tokens](authentication.md#access-tokens)).
   The rule names it by its id, from `gxctl token list`. Its secret
   isn't needed: don't store it in the CI system.

   ```bash
   gxctl token create ci-deploy --days 365 --service-account --project infra --role operator
   gxctl token list
   ```

2. Add the federation, with one rule:

   ```bash
   gxctl federation add acme github \
     --issuer https://token.actions.githubusercontent.com \
     --audience glidex \
     --name "GitHub Actions" \
     --match repository=acme/infra --match ref=refs/heads/main \
     --service-account <sa-token-id> --ttl 900
   ```

   Glidex reads the issuer at once; if it can't, the federation is
   refused (`422 issuer_unreachable`).

3. Check it:

   ```bash
   gxctl federation list acme
   gxctl federation show acme github
   ```

   Each rule shows its claims, the service account (by name and
   project, when you can list it) and its token lifetime.

Several rules go in a file, a JSON list, with `--rules-file` instead of
`--match`:

```json
[
  {"match": {"repository": "acme/infra", "ref": "refs/heads/main"},
   "service_account": "<sa-token-id>", "ttl_secs": 900},
  {"match": {"sub": "repo:acme/infra:environment:production"},
   "service_account": "<other-sa-token-id>", "ttl_secs": 600}
]
```

```bash
gxctl federation add acme github --issuer https://token.actions.githubusercontent.com \
  --audience glidex --rules-file rules.json
```

Enable, disable or remove it:

```bash
gxctl federation disable acme github
gxctl federation enable acme github
gxctl federation remove acme github
```

`gxctl` can't change the rules of an existing federation. Use the API's
`PATCH /tenants/{id}/federations/{federation}` with
`{"changes": {"rules": [...]}}` (the list replaces all the rules), or
remove the federation and add it again.

## The federation

| Field | What it is |
|---|---|
| `id` | `a-z`, `0-9` and `-`, 1–48 characters; unique in the tenant. Can't be changed. `vm` is taken (see [A VM's identity token](#a-vms-identity-token)) |
| `display_name` | Optional, at most 128 characters |
| `issuer` | The issuer's URL exactly as its tokens carry it in `iss`: `https://…`. A trailing `/` is dropped |
| `audience` | What the workload asks its issuer for, and what the token's `aud` must hold (GitHub's `audience`, GitLab's `id_tokens` `aud`). At most 256 characters |
| `enabled` | `true` by default. A disabled federation exchanges nothing, and the tokens it gave stop working until it is enabled again |
| `rules` | In order; the first that matches maps the token. At most 50 |
| `kind` | `jwt`, the only kind |
| `tenant_id`, `created_by`, `created_at`, `updated_at` | Set by Glidex |

A rule:

| Field | What it is |
|---|---|
| `match` | Claim name to exact value. Every claim must be in the token, as a string, with that value. It must name at least one of `repository`, `project_path` or `sub`. No wildcards: `*` is refused. Names are letters, digits, `_`, `-`, `.`, `:`, at most 64 characters; values at most 256 |
| `service_account` | A service account's token **id** (never its secret), in one of the tenant's projects (`422 invalid_federation` otherwise) |
| `ttl_secs` | How long the Glidex token lives: 60–3600 seconds, 900 by default, and never past the service account's own expiry |

A tenant has at most 20 federations.

### The issuer

When a federation is added, or its issuer changed, Glidex reads the
issuer's `<issuer>/.well-known/openid-configuration` and the keys at its
`jwks_uri`:

- the document's `issuer` must be the federation's, and `jwks_uri` must
  be `https`;
- redirects aren't followed, and each read has 10 seconds;
- the keys are kept for an hour, and read again sooner when a token is
  signed with a key they don't have (at most once a minute);
- only public addresses are read: the issuer's and the keys' host names
  must resolve to public addresses, and a URL naming a loopback,
  private, link-local or unique-local address is refused
  (`422 issuer_unreachable`, *has no public address*).

So the control plane needs outbound HTTPS to the issuer. For an issuer
on your own network (a self-hosted GitLab, an internal Kubernetes API),
an operator sets `auth.federation.allow_private_issuers` to `true` in
the [configuration](configuration.md); that lets every tenant
administrator use internal addresses, so turn it on only when needed.
Common issuers:

| Platform | `issuer` | Claims to pin |
|---|---|---|
| GitHub Actions | `https://token.actions.githubusercontent.com` | `repository`, with `ref` or `environment`; or `sub` (`repo:<owner>/<repo>:ref:refs/heads/main`, `repo:<owner>/<repo>:environment:<name>`) |
| GitLab CI (gitlab.com) | `https://gitlab.com` | `project_path`, with `ref` and `ref_type` |
| Kubernetes | The cluster's service account issuer (`--service-account-issuer`), reachable from Glidex: see [From a Kubernetes pod](#from-a-kubernetes-pod) | `sub` (`system:serviceaccount:<namespace>:<name>`) |

<!-- TODO(verify): GitLab isn't exercised end to end (GitHub's issuer, a mock issuer and Kubernetes are); confirm it, including whether GitLab ID tokens (which may live as long as the job's timeout) stay within the one-hour limit. -->

## The exchange

The workload posts its token to `POST /auth/exchange`, without any other
credential, as a form or JSON:

| Field | Value |
|---|---|
| `grant_type` | `urn:ietf:params:oauth:grant-type:token-exchange` |
| `subject_token_type` | `urn:ietf:params:oauth:token-type:jwt` |
| `subject_token` | The workload's JWT |
| `federation` | `<tenant slug>/<federation id>` |

The answer (`200`, with `Cache-Control: no-store`):

```json
{
  "access_token": "<token>",
  "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
  "token_type": "Bearer",
  "expires_in": 900
}
```

Send `access_token` as `Authorization: Bearer <token>`, like any API
token; `gxctl` takes it from `GLIDEX_TOKEN`.

The workload's token is accepted when:

- it is signed with one of the issuer's keys, with RS256 or ES256;
- its `iss` is the federation's issuer and its `aud` holds the
  federation's audience;
- it is current (`exp`, `nbf`, `iat`, with 60 seconds of clock skew),
  and valid for at most an hour from `iat` to `exp`;
- a rule matches, and its service account still exists, is the
  tenant's and hasn't expired;
- it wasn't exchanged before: each workload token is exchanged once
  (by its `jti`, or the whole token when it has none). Get a new one
  from the issuer for each exchange.

Errors are OAuth's, not Glidex errors:

| Status | `error` | Meaning |
|---|---|---|
| 400 | `invalid_request` | The request is malformed: a wrong `grant_type` or `subject_token_type`, no token (or one over 16 KiB), `federation` not `<tenant>/<id>` |
| 400 | `invalid_grant` | The token can't be exchanged. Every refusal answers the same, whatever the reason; the reason is in the [audit log](#audit) |
| 429 | `slow_down` | Over 30 exchanges a minute for this federation; retry later |

### From GitHub Actions

The job needs `permissions: id-token: write`. It asks GitHub for a
token with the federation's audience, exchanges it, and masks the
result:

```yaml
permissions:
  id-token: write
  contents: read

steps:
  - name: Glidex token
    run: |
      jwt=$(curl -sS -H "Authorization: bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" \
        "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=glidex" | jq -r .value)
      token=$(curl -sS --fail-with-body --cacert tls.crt \
        https://host.example.org:8841/auth/exchange \
        --data-urlencode grant_type=urn:ietf:params:oauth:grant-type:token-exchange \
        --data-urlencode subject_token_type=urn:ietf:params:oauth:token-type:jwt \
        --data-urlencode "subject_token=$jwt" \
        --data-urlencode federation=acme/github | jq -r .access_token)
      echo "::add-mask::$token"
      echo "GLIDEX_TOKEN=$token" >> "$GITHUB_ENV"
  - run: gxctl --url https://host.example.org:8841 --project infra list
    env:
      GLIDEX_CA_CERT: tls.crt
      GLIDEX_CONFIG: ""
```

The runner must reach the API, and trust its certificate (`tls.crt`
here, see [TLS](tls.md)).

### From a Kubernetes pod

A pod exchanges its **projected service account token**: Kubernetes
writes a token for the federation's audience into the pod and renews
it, so the pod stores no glidex secret. Glidex reads the cluster's
issuer like any other's: its discovery and keys, over HTTPS, without
credentials.

Managed clusters can usually publish a public issuer for this (EKS's
OIDC provider, GKE's issuer, AKS's OIDC issuer feature); use it, and
skip the rest of this list. A cluster you run yourself (k3s, kubeadm)
needs, on its side:

- **An issuer Glidex reaches**, usually the API server's own URL:
  `--service-account-issuer=https://k8s.example.com:6443` and
  `--service-account-jwks-uri=https://k8s.example.com:6443/openid/v1/jwks`
  on the API server (k3s: `kube-apiserver-arg`). Changing the issuer of
  a running cluster makes its existing tokens fail unless the old one
  stays as a second `--service-account-issuer` (the first signs, all are
  accepted).
- **Discovery readable without credentials**: `--anonymous-auth=true`
  and the built-in role that reads it bound to anonymous callers:

  ```bash
  kubectl create clusterrolebinding service-account-issuer-discovery \
    --clusterrole=system:service-account-issuer-discovery --group=system:unauthenticated
  ```

  Anonymous callers get only what RBAC binds to `system:unauthenticated`.

and, on Glidex's side, when the API server is on a private address with
its own CA:

- `auth.federation.allow_private_issuers` set to `true` (see
  [The issuer](#the-issuer));
- the API server's CA in the **system trust store** of every server of
  the cluster, then the control plane restarted. Glidex checks an
  issuer's certificate against the host's trust store; a federation has
  no CA of its own. On Debian and Ubuntu:

  ```bash
  sudo install -m 0644 k8s-ca.crt /usr/local/share/ca-certificates/k8s-ca.crt
  sudo update-ca-certificates
  sudo systemctl restart glidex-control-plane
  ```

  Every program on the host then trusts that CA.

Without these, adding the federation is refused with `422
issuer_unreachable`: *is not a public address* while private issuers
aren't allowed, *can't reach* while the CA isn't trusted.

The federation names the issuer exactly as the tokens carry it, the
audience the pods ask for, and the service account by its `sub`:

```bash
gxctl federation add acme ci-deploy --issuer https://k8s.example.com:6443 \
  --audience glidex --match sub=system:serviceaccount:ci:deployer \
  --service-account <service account id>
```

The pod mounts a token for that audience, valid for at most an hour
(Glidex refuses longer ones), and exchanges a fresh read of it each time:

```yaml
apiVersion: v1
kind: Pod
metadata:
  name: deploy
  namespace: ci
spec:
  serviceAccountName: deployer
  containers:
    - name: deploy
      image: curlimages/curl
      command:
        - sh
        - -c
        - |
          curl -sS --fail-with-body --cacert /etc/glidex/tls.crt -o /tmp/ex \
            https://host.example.org:8841/auth/exchange \
            --data-urlencode grant_type=urn:ietf:params:oauth:grant-type:token-exchange \
            --data-urlencode subject_token_type=urn:ietf:params:oauth:token-type:jwt \
            --data-urlencode subject_token@/var/run/glidex/token \
            --data-urlencode federation=acme/ci-deploy
          # access_token in /tmp/ex: send it as "Authorization: Bearer"
      volumeMounts:
        - { name: glidex-token, mountPath: /var/run/glidex, readOnly: true }
        - { name: glidex-ca, mountPath: /etc/glidex, readOnly: true }
  volumes:
    - name: glidex-token
      projected:
        sources:
          - serviceAccountToken: { audience: glidex, expirationSeconds: 600, path: token }
    - name: glidex-ca
      configMap: { name: glidex-ca }   # the API's certificate, as tls.crt
```

Each token is exchanged once. The kubelet replaces the file only when
80% of the token's life has passed (8 minutes for 600 s), so exchange
once per job and use the Glidex token for its work, rather than
exchanging on every call.

### From any OIDC issuer

The same request as JSON:

```bash
curl --fail-with-body --cacert tls.crt -X POST https://host.example.org:8841/auth/exchange \
  -H 'Content-Type: application/json' -d '{
  "grant_type": "urn:ietf:params:oauth:grant-type:token-exchange",
  "subject_token_type": "urn:ietf:params:oauth:token-type:jwt",
  "subject_token": "<oidc-token>",
  "federation": "acme/github"
}'
```

### A VM's identity token

A tenant has one federation it needn't add: `<tenant slug>/vm`. It takes
the identity token of one of the tenant's own VMs (see [Workload
identity](../user-guide/vms.md#workload-identity)) and gives the token
of the VM's service account, as the metadata endpoint's
`/v1/glidex/token` does. It is for software that got the VM's identity
token and runs somewhere else, such as a build container the VM hands
it to. The token is accepted when:

- it is an identity token of the tenant's directory, signed with its
  keys, unexpired, and its `aud` is this cluster's id (`cluster` in the
  metadata endpoint's `/v1/instance`);
- its VM still exists, runs, is the tenant's, and has a service
  account;
- it wasn't exchanged before (by its `jti`).

The answer and the errors are those above; the token lives 15 minutes,
never past the service account's expiry.

## The token it gives

- It acts as the rule's service account: the same roles, in the same
  project, and nothing a service account couldn't do (it can't make
  tokens, for one).
- It lives the rule's `ttl_secs`, and never past the service account's
  expiry. It can't be renewed: exchange a new workload token.
- It isn't listed by `gxctl token list` or `/tokens`, and can't be
  revoked on its own. It stops working when:
  - it expires;
  - the federation is disabled (until it is enabled again) or removed;
  - its rule is removed, or the rule's claims or service account
    change (a new `ttl_secs` or order doesn't end it);
  - the service account is revoked or expires.

To cut off a federation's jobs at once, disable it; to end their tokens
for good, remove the rule or the federation, or revoke the service
account.

## Audit

- Adding, changing and removing a federation are recorded as
  `manageTenantFederations`, with target `federation:<tenant>/<id>`; an
  added one also records its issuer and rules.
- Every exchange, granted or not, is recorded as `exchangeToken` by
  `system:federation:<tenant>/<id>`. A granted one names the service
  account (`token:<id>`), the federated token's id, its lifetime, and
  the token's `sub` with `repository`, `ref`, `environment`,
  `project_path` and `workflow` when present. A refused one has the
  reason. The workload's JWT is never recorded.
- Requests made with the Glidex token are recorded as the service
  account's token, with the federated token's id.

These entries have no project: `auditor` and `system-admin` read them
(see [Audit log](access-control.md#audit-log)). For a tenant of a
[hosted directory](authentication.md#hosting-other-organizations-directories),
they are in that directory's own audit log instead, read by its
directory administrators and auditors.

```bash
gxctl audit --limit 50
```

## Keeping it safe

- **Pin narrowly.** Match the repository or project and the branch or
  environment that deploys, not a whole organization. A token from any
  other repository, branch or fork is then refused. On GitHub, pin
  `environment` (or a `sub` with it) to use the environment's
  protection rules.
- **Least privilege.** One service account per pipeline, with the
  smallest project role it needs (`operator` to start and stop,
  `editor` to create); avoid `owner`, which manages the project's
  bindings.
- **Short lifetimes.** Keep `ttl_secs` to the job's length; the default
  is 15 minutes.
- **A dedicated audience.** Use an audience only for this Glidex site,
  so tokens meant for other services can't be exchanged here.
- **Keep the token out of logs.** Mask it in the CI system, and don't
  echo it or pass it on the command line.
- **Review.** `gxctl federation list <tenant>` and the `exchangeToken`
  entries in the audit log; remove federations and rules you no longer
  use.
