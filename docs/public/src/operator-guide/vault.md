# VMs in Vault and OpenBao

A Vault or OpenBao server can log a glidex VM in by its **identity
token**, as it logs in any workload whose OpenID provider it trusts.
Software in the VM then reads its secrets with no Vault token, AppRole
secret ID or certificate stored in the guest. It asks the metadata
endpoint for a token (see [Workload
identity](../user-guide/vms.md#workload-identity)) and logs in with it.

Nothing changes in glidex's tokens. Vault trusts your directory's issuer
through a **JWT auth mount**, and a role on that mount says which VMs
may log in and with which policies. OpenBao is a fork of Vault with the
same JWT auth API: everything on this page applies to both. The commands
below use `bao`; with Vault, type `vault` instead.

| Glidex | Vault |
|---|---|
| The VM's SPIFFE ID, `spiffe://<trust domain>/tenant/<t>/project/<p>/vm/<id>` (the token's `sub`) | The **entity alias** name: one entity per VM, never reused |
| The VM's tenant, project and name | Alias metadata **`tenant`**, **`project`** and **`vm_name`**, for templated policies |
| The token's audience | The role's `bound_audiences` |
| The project (`glidex.tenant`, `glidex.project`) | The role's `bound_claims`: the role admits only that project's VMs |

Tenants and projects appear by their **slugs**, as the token carries
them. Renaming a tenant or a project changes what the role must match.

## What it is for

- **Secrets without a secret zero.** A VM reads a database password, an
  API key or a TLS key from Vault, with nothing stored in its image or
  seed to unlock Vault with.
- **One role per project.** Every VM later made in the project can log
  in, with no change in Vault; a deleted VM can't log in again once its
  last token expires.
- **Dynamic credentials.** Vault's database, PKI or cloud secrets engines
  give each VM its own short-lived credentials, tied to its entity.
- **Knowing which VM did it.** Vault's audit log records each request's
  entity alias: the VM's SPIFFE ID, which names its tenant, project and
  VM id.

## What you need

- Vault, or OpenBao, with the JWT auth method (both include it).
- Your directory's **issuer**, reachable from the Vault servers over
  HTTPS: `<issuer>/.well-known/openid-configuration` and the keys it
  points to. Vault reads the keys through it, so a rotated signing key
  needs no change in Vault. The issuer is `<auth.issuer_base>/d/<directory>`
  (`/d/local` for this host's own directory), or the web UI's published
  address when `auth.issuer_base` isn't set. See
  [Configuration](configuration.md). `gxctl directory keys` prints it.
- The issuer's CA certificate, if Vault doesn't already trust it (a
  private CA, or glidex's own self-signed certificate).
- An **audience**: the value guests ask for and the role requires. Any
  string works as long as both sides use it; the Vault server's name
  (`vault.example.com`) is a good choice. Use a distinct one for each
  Vault cluster.

## The configuration

glidex prints the commands for you, so the JSON pointers and the
audience list are right:

```bash
gxctl directory vault-auth --audience vault.example.com \
  --tenant acme --project web --ca-file glidex-ca.pem > glidex-vault.sh
```

Leave out `--ca-file` when the issuer's certificate is publicly trusted.
`--role` names the role (`acme-web` by default), `--policy` gives its
policies, comma-separated (the role's name by default), `--mount` a
mount other than `jwt`, and `--cli vault` prints `vault` for `bao`. The
same is on the directory's page in the web UI (**Vault and OpenBao**,
with **Copy**) and at
[`GET /directory/vault-authentication`](../api/rest.md). Anyone signed
in to the directory may read it: it holds only the issuer's public facts.

The commands look like this:

```bash
# bao auth enable -path=jwt jwt   (once, if the mount doesn't exist yet)
bao write auth/jwt/config - <<'GLIDEX'
{
  "bound_issuer": "https://glidex.example.com/d/local",
  "oidc_discovery_url": "https://glidex.example.com/d/local"
}
GLIDEX
bao write auth/jwt/role/acme-web - <<'GLIDEX'
{
  "bound_audiences": [
    "vault.example.com"
  ],
  "bound_claims": {
    "/glidex/project": "web",
    "/glidex/tenant": "acme"
  },
  "bound_claims_type": "string",
  "claim_mappings": {
    "/glidex/project": "project",
    "/glidex/tenant": "tenant",
    "/glidex/vm/name": "vm_name"
  },
  "role_type": "jwt",
  "token_policies": [
    "acme-web"
  ],
  "token_ttl": 900,
  "user_claim": "sub"
}
GLIDEX
```

Run them with a Vault token that may manage auth methods. The mount's
config is the same for every project; run `gxctl directory vault-auth`
again for each other project, and keep only its role's command. Vault
still checks each token's signature, `iss`, `aud` and expiry itself.

To admit **one VM** rather than a project, add its SPIFFE ID (the `sub`
of any of its identity tokens) to the role as `"bound_subject"`.

## Granting access

The role gives each VM's Vault token the role's policies. A policy can
name the project's path outright:

```hcl
# acme-web
path "secret/data/acme/web/*" {
  capabilities = ["read"]
}
```

Or one templated policy can serve every project's role, from the alias
metadata. Find the mount's accessor with `bao auth list` (it looks like
`auth_jwt_1a2b3c4d`):

```hcl
# glidex-project
path "secret/data/{{identity.entity.aliases.auth_jwt_1a2b3c4d.metadata.tenant}}/{{identity.entity.aliases.auth_jwt_1a2b3c4d.metadata.project}}/*" {
  capabilities = ["read"]
}
```

```bash
bao policy write glidex-project glidex-project.hcl
gxctl directory vault-auth --audience vault.example.com \
  --tenant acme --project web --policy glidex-project
```

Each project's VMs then read only `secret/data/<tenant>/<project>/…`.

## Limits

- **Rights are per VM.** Every process in the VM can get its token; to
  give two programs different rights, run them in two VMs.
- **Roles follow slugs.** Renaming a tenant or a project changes what its
  role must match: update `bound_claims` with it.
- **Vault must reach the issuer** over HTTPS to fetch its keys.

## Keeping it safe

- **A token is a login.** Every process in the VM can get one, as on any
  cloud. Give the role only the policies the VM's software needs.
- **Use a distinct audience** for each Vault cluster. A token minted for
  one is then refused by another, and by Kubernetes or AWS.
- **Tokens are short-lived** (15 minutes by default, 1 hour at most), and
  the role's Vault tokens last 15 minutes too (`token_ttl`). Vault accepts
  a glidex token until it expires, plus Vault's leeway (150 s by default);
  deleting a VM stops it getting new ones.
- **Rotating the directory's signing key** needs nothing in Vault: it
  reads the new key from the issuer's JWKS.
