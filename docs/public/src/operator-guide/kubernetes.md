# VMs in Kubernetes

A Kubernetes cluster can accept a glidex VM's **identity token** as a
login, just as it accepts tokens from any OpenID provider. Software in the
VM then calls the Kubernetes API with no kubeconfig secret, no client
certificate and no service account token stored in the guest. It asks
the metadata endpoint for a token (see [Workload
identity](../user-guide/vms.md#workload-identity)) and sends it as a
bearer token.

Nothing changes in glidex's tokens. The Kubernetes API server trusts your
directory's issuer through its **JWT authenticator** (structured
authentication configuration), and RBAC decides what each VM may do.

| Glidex | Kubernetes |
|---|---|
| The VM's SPIFFE ID, `spiffe://<trust domain>/tenant/<t>/project/<p>/vm/<id>` (the token's `sub`) | User **`glidex:spiffe://…`**, unique to the VM and never reused |
| The VM's tenant | Group **`glidex:tenant:<tenant>`** |
| The VM's project | Group **`glidex:project:<tenant>/<project>`** |

Tenants and projects appear by their **slugs**, as the token carries
them. Renaming a tenant or a project changes its group, and bindings to
the old name stop matching. A binding to one VM's user never changes.

## What it is for

Each VM signs in to Kubernetes as itself, so the cluster's RBAC can say
what each VM, or each project's VMs, may do:

- **Deploying from a VM.** A build or deploy runner in a VM applies
  manifests to its namespace with `kubectl` or `helm`. No kubeconfig
  with a long-lived token is copied into the VM, and there is nothing to
  rotate when the runner is replaced.
- **Reading what the cluster keeps.** A VM reads a ConfigMap or a Secret
  by name, with a Role that allows only that one. The secret is kept,
  rotated and audited in the cluster; the VM stores only what it reads.
- **Watching or operating the cluster from outside it.** A monitoring,
  backup or admin VM lists pods, reads events or scales a deployment,
  with only the role that needs.
- **One project, one namespace.** Bind a project's group in its namespace
  once. Every VM later made in the project has the access, without a
  change in the cluster; a deleted VM loses it when its last token
  expires.
- **Knowing which VM did it.** The API server's audit log records each
  request's user: the VM's SPIFFE ID, which names its tenant, project and
  VM id.

The other direction, software in a pod calling glidex, is a
[workload federation](workload-federation.md) that trusts the cluster's
service account issuer:

| Who calls | What | How |
|---|---|---|
| Software in a glidex VM | The Kubernetes API | This page: the API server trusts the directory's issuer |
| Software in a Kubernetes pod | The glidex API | [Workload federation](workload-federation.md#from-a-kubernetes-pod): the tenant trusts the cluster's issuer |

## What you need

- A Kubernetes API server that takes an `AuthenticationConfiguration`
  of `apiserver.config.k8s.io/v1`. That is Kubernetes 1.34 and later
  (k3s and RKE2 of the same version). Releases 1.30–1.33 use `v1beta1`
  instead: check that release's reference before using the file below.
- Your directory's **issuer**, reachable from the API server over HTTPS:
  `<issuer>/.well-known/openid-configuration` and the keys it points to.
  The issuer is `<auth.issuer_base>/d/<directory>` (`/d/local` for this
  host's own directory), or the web UI's published address when
  `auth.issuer_base` isn't set. See
  [Configuration](configuration.md). `gxctl directory keys` prints it.
- The issuer's CA certificate, if the API server doesn't already trust
  it (a private CA, or glidex's own self-signed certificate).
- An **audience**: the value guests ask for and the API server requires.
  The API server's URL is the usual choice (`https://k8s.example.com:6443`);
  any string the cluster names works, as long as both sides use it.

## The configuration

glidex prints the file for you, so the prefixes and the CEL quoting are
right:

```bash
gxctl directory kubernetes-auth --audience https://k8s.example.com:6443 \
  --ca-file glidex-ca.pem > glidex-auth.yaml
```

Leave out `--ca-file` when the issuer's certificate is publicly trusted.
Add `--tenant acme --project web --with-binding` to also print an
example RoleBinding for that project (below). The same is on the
directory's page in the web UI (**Kubernetes**, with **Copy**) and at
[`GET /directory/kubernetes-authentication`](../api/rest.md). Anyone
signed in to the directory may read it: it holds only the issuer's
public facts.

The file looks like this:

```yaml
apiVersion: apiserver.config.k8s.io/v1
kind: AuthenticationConfiguration
jwt:
  - issuer:
      url: "https://glidex.example.com/d/local"
      audiences:
        - "https://k8s.example.com:6443"
    claimValidationRules:
      - expression: "claims.sub.startsWith('spiffe://local.glidex.example.com/')"
        message: "not a VM of this glidex directory"
    claimMappings:
      username:
        expression: "'glidex:' + claims.sub"
      groups:
        expression: "['glidex:tenant:' + claims.glidex.tenant, 'glidex:project:' + claims.glidex.tenant + '/' + claims.glidex.project]"
      uid:
        expression: "claims.sub"
```

The claim rule accepts only tokens for your directory's trust domain.
The API server still checks the signature, `iss`, `aud` and expiry
itself.

## Giving it to the API server

Put the file on each control-plane node and pass it with
`--authentication-config`. The API server rereads the file when it
changes, so later edits need no restart.

**k3s** (in `/etc/rancher/k3s/config.yaml`, then restart k3s):

```yaml
kube-apiserver-arg:
  - authentication-config=/etc/rancher/k3s/glidex-auth.yaml
```

**kubeadm**: add the flag
`--authentication-config=/etc/kubernetes/glidex-auth.yaml` to the API
server's arguments (`apiServer.extraArgs` in the kubeadm configuration),
and mount the file into its static pod (`apiServer.extraVolumes`).

`--authentication-config` replaces the `--oidc-*` flags; the two can't
be combined. If the cluster already trusts another OIDC issuer through
those flags, move it into the same file as a second `jwt` entry. The
issuer must also differ from the cluster's own service account issuer
(`--service-account-issuer`).

## Granting access

A VM that signs in has no rights until RBAC gives it some. Bind a whole
project's VMs by their group:

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: "glidex-acme-web"
  namespace: web
subjects:
  - kind: Group
    apiGroup: rbac.authorization.k8s.io
    name: "glidex:project:acme/web"
roleRef:
  kind: ClusterRole
  apiGroup: rbac.authorization.k8s.io
  name: view
```

Or bind one VM by its user, `glidex:spiffe://<trust domain>/tenant/acme/project/web/vm/<VM id>`
(`kind: User`). A group `glidex:tenant:<tenant>` binding covers every
project of the tenant; keep those rare.

### A VM that deploys to one namespace

Give one VM, a deploy runner, the built-in `edit` role in its namespace:

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: "glidex-deployer"
  namespace: web
subjects:
  - kind: User
    apiGroup: rbac.authorization.k8s.io
    name: "glidex:spiffe://local.glidex.example.com/tenant/acme/project/web/vm/<VM id>"
roleRef:
  kind: ClusterRole
  apiGroup: rbac.authorization.k8s.io
  name: edit
```

In the VM, each job asks for a fresh token and deploys:

```bash
API=https://k8s.example.com:6443
TOKEN=$(curl -sfG -H 'Metadata-Flavor: Glidex' \
  --data-urlencode "audience=$API" http://169.254.169.254/v1/identity)
kubectl --server "$API" --token "$TOKEN" -n web apply -f deploy/
```

### A project's VMs that read one Secret

Let every VM of `acme/web` read the Secret `db`, and nothing else:

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: "read-db-secret"
  namespace: web
rules:
  - apiGroups: [""]
    resources: ["secrets"]
    resourceNames: ["db"]
    verbs: ["get"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: "glidex-acme-web-db"
  namespace: web
subjects:
  - kind: Group
    apiGroup: rbac.authorization.k8s.io
    name: "glidex:project:acme/web"
roleRef:
  kind: Role
  apiGroup: rbac.authorization.k8s.io
  name: read-db-secret
```

In the VM, write the value to a file only root reads, rather than to
the terminal:

```bash
umask 077
kubectl --server "$API" --token "$TOKEN" -n web get secret db \
  -o jsonpath='{.data.password}' | base64 -d > /run/app/db-password
```

To see what a VM may do, run `kubectl auth can-i --list -n web` in it
with its token, or, as a cluster admin,
`kubectl auth can-i --list -n web --as 'glidex:spiffe://…' --as-group 'glidex:project:acme/web'`.

## Limits

- **For VMs, not pods.** This signs glidex VMs in to Kubernetes; pods
  calling glidex use a [workload federation](workload-federation.md).
- **Rights are per VM.** Every process in the VM can get its token; to
  give two programs different rights, run them in two VMs.
- **Groups follow slugs.** Renaming a tenant or a project changes its
  group: update the bindings with it. Bind a VM's user where that
  matters.
- **The API server must reach the issuer** over HTTPS to fetch its keys.

## Keeping it safe

- **A token is a login.** Every process in the VM can get one, as on any
  cloud. Bind only what the VM's software needs.
- **Use a distinct audience** for each cluster. A token minted for one
  API server is then refused by another, and by AWS or Vault.
- **Tokens are short-lived** (15 minutes by default, 1 hour at most).
  Kubernetes can't revoke one early. Deleting a VM stops it getting new
  tokens; a token it already has works until it expires.
- **Rotating the directory's signing key** needs nothing on the cluster:
  the API server reads the new key from the issuer's JWKS.
