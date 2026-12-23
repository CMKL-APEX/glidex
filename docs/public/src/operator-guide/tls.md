# TLS certificates

The control plane API (port 8841) and the web UI (port 5173) serve HTTPS
on every address of the host. Each uses a self-signed certificate unless
you give it your own. Local `gxctl` users on the Unix socket don't use
TLS at all.

Every TLS endpoint, the cluster's own connections included, offers the
hybrid post-quantum key exchange X25519MLKEM768 first, so traffic
recorded today can't be read later with a quantum computer. Current
browsers and curl use it. A client without it still connects with a
classical key exchange. Certificates and signatures stay classical.

## Self-signed certificates

On first start, the control plane and the web UI each generate a
certificate (ECDSA P-256, valid for five years) for this host's names
and addresses: its fully qualified name, its host name, `localhost`, the
loopback addresses and the addresses of its interfaces at that moment.

| Service | Certificate | Key |
|---|---|---|
| Control plane | `/var/lib/glidex-control-plane/.glidex/tls/cp.crt` | `cp.key` next to it, mode 0600 |
| Web UI | `/var/lib/glidex-ui/tls/ui.crt` | `ui.key` next to it, mode 0600 |

A certificate is kept as long as it loads and is valid for more than 30
more days, so its fingerprint stays the same for the clients that trust
it. It is regenerated when it is missing, unreadable or close to expiry.

### Fingerprints

Browsers warn about a self-signed certificate. Before you accept it,
compare the SHA-256 fingerprint the browser shows with the one the
service printed:

- the installer prints both at the end of every run;
- the control plane logs it at every start (`SHA-256:` line):

  ```bash
  journalctl -u glidex-control-plane -b | grep SHA-256
  journalctl -u glidex-ui -b | grep fingerprint
  ```

- or compute it from the certificate:

  ```bash
  openssl x509 -in /run/glidex-cp/tls.crt -noout -fingerprint -sha256
  sudo openssl x509 -in /var/lib/glidex-ui/tls/ui.crt -noout -fingerprint -sha256
  ```

`/run/glidex-cp/tls.crt` is a public copy of the API's certificate (never
the key) that the control plane writes at every start and after it
reloads a replaced certificate, for local clients to trust.

### New names or addresses

A self-signed certificate only covers the names and addresses the host
had when it was made. After you rename the host or give it a new address
clients will use, generate new ones:

```bash
sudo systemctl stop glidex-ui glidex-control-plane
sudo rm /var/lib/glidex-control-plane/.glidex/tls/cp.{crt,key} \
        /var/lib/glidex-ui/tls/ui.{crt,key}
sudo systemctl start glidex-control-plane glidex-ui
```

The fingerprints change: tell your users, and update `gxctl` profiles
that pinned the old one (see [gxctl](#gxctl)). Running VMs are not
affected.

## Your own certificate

Use a certificate from your CA for anything users reach over the
network. Put the files somewhere outside `/home`, for example
`/etc/glidex/tls/`; the certificate must be readable by the service's
user, the key only by root:

```bash
sudo install -d -m 0755 /etc/glidex/tls
sudo install -m 0644 glidex.crt /etc/glidex/tls/glidex.crt   # chain, leaf first
sudo install -m 0600 glidex.key /etc/glidex/tls/glidex.key
```

The certificate must name what users type: the host's DNS name (and its
address, if they use it).

### API (control plane)

In `/etc/glidex/control-plane.json`:

```json
{ "tls": { "cert": "/etc/glidex/tls/glidex.crt" } }
```

Give the key as the `tls-key` credential:

```bash
sudo systemctl edit glidex-control-plane
```

```ini
[Service]
LoadCredential=tls-key:/etc/glidex/tls/glidex.key
```

```bash
sudo systemctl restart glidex-control-plane
```

`tls.key` can name the key file instead, but then it must be readable by
the `glidex` user; the credential keeps it root-only.

### Web UI

```bash
sudo systemctl edit glidex-ui
```

```ini
[Service]
Environment=GLIDEX_UI_TLS_CERT=/etc/glidex/tls/glidex.crt
LoadCredential=ui-tls-key:/etc/glidex/tls/glidex.key
```

```bash
sudo systemctl restart glidex-ui
```

With a configured certificate the UI also sends
`Strict-Transport-Security`.

If users reach the UI under a name that isn't one of the host's own,
also set `GLIDEX_UI_HOSTS` (see [Configuration](configuration.md#web-ui)).
The control plane accepts the browser's requests through the UI for
any name the UI serves.

### Renewing

Both services check their certificate and key files once a minute and
serve a replaced pair without a restart. Replace each file in one step
(write a new file, then `mv` it over the old one), the key and the
certificate in either order: until the two match again, the service
keeps serving the previous pair and logs a warning. The control plane
also refreshes its public copy, `/run/glidex-cp/tls.crt`.

When directories of other organizations trust the cluster, the control
plane serving its API address holds a renewed certificate until they
know it, or until 7 days before the old one expires (see
[Clusters](clusters.md)).

A key given as a systemd credential (`LoadCredential=`) is copied when
the service starts, so a renewal that changes the key needs a restart;
running VMs keep running:

```bash
sudo systemctl restart glidex-control-plane glidex-ui
```

`journalctl -u glidex-ui` (or `-u glidex-control-plane`) shows
`TLS certificate reloaded` with the new fingerprint.

### Behind Cloudflare

When users reach the UI through Cloudflare (a proxied DNS record or a
Cloudflare Tunnel), Cloudflare can check the UI's certificate instead of
skipping the check. A Cloudflare Origin CA certificate does for this:
Cloudflare trusts it, browsers don't, and it lasts up to 15 years.

1. In the Cloudflare dashboard, **SSL/TLS** → **Origin Server** →
   **Create Certificate**, for the UI's name (`glidex.example.com`), in
   PEM. The key is shown once: save it straight to a file on the host.
2. Install the pair as in [Your own certificate](#your-own-certificate)
   and give it to the UI as in [Web UI](#web-ui), on every host
   Cloudflare sends requests to. `journalctl -u glidex-ui` shows
   `self_signed=false` and the certificate's fingerprint.
3. Have Cloudflare check it:
   - **Tunnel:** in **Zero Trust** → **Networks** → **Tunnels**, the
     public hostname's **Additional application settings** → **TLS**:
     **Origin Server Name** set to the UI's name (the service is usually
     `https://localhost:<port>`, which the certificate doesn't name) and
     **No TLS Verify** off. `cloudflared` trusts the Origin CA without
     a **CA Pool**.
   - **Proxied DNS record:** the zone's SSL/TLS mode **Full (strict)**.

Check it on the host, against Cloudflare's Origin CA root
(`origin_ca_ecc_root.pem` or `origin_ca_rsa_root.pem`, from Cloudflare's
documentation, matching the key type):

```bash
openssl s_client -connect 127.0.0.1:5173 -servername glidex.example.com \
  -verify_hostname glidex.example.com -CAfile origin_ca_ecc_root.pem </dev/null
```

It should end with `Verify return code: 0 (ok)`. A tunnel that can't
verify the UI logs `x509: certificate signed by unknown authority` in
`journalctl -u cloudflared`, and Cloudflare answers 502.

- **No TLS Verify is set per public hostname.** After changing a
  tunnel's settings, check its other hostnames: one whose service has a
  self-signed certificate and no longer skips the check gets 502s.
- **Browsers reaching the host directly** get a certificate warning for
  any name but its Tailscale names, as with the self-signed one. Use
  `GLIDEX_UI_TLS_TAILSCALE` for direct access.
- **HSTS:** with the certificate configured the UI sends
  `Strict-Transport-Security`, which reaches browsers through Cloudflare.
- **The name:** a cluster server accepts the name in `cluster.ui_url`;
  otherwise list it in `GLIDEX_UI_HOSTS`. With a tunnel, set
  `GLIDEX_UI_CLIENT_IP_HEADER=CF-Connecting-IP` so the audit records the
  browser's address rather than the tunnel's
  ([Configuration](configuration.md#web-ui)).

## Tailscale certificates

On a host that is on a [Tailscale](https://tailscale.com) tailnet with
HTTPS certificates enabled (admin console → DNS → HTTPS Certificates),
the web UI can serve the node's Let's Encrypt certificate to browsers
that open `https://<node>.<tailnet>.ts.net:5173`. There's no browser
warning and no fingerprint to compare. Every other name and address
keeps the UI's usual certificate, and the API on port 8841 is
unchanged.

Before you turn it on: every Let's Encrypt certificate is published in
public Certificate Transparency logs, so `<node>.<tailnet>.ts.net`
becomes public. Tailscale can give your tailnet a randomly generated
DNS name that reveals less. The name only resolves and routes inside
the tailnet; use Tailscale ACLs to limit who can reach port 5173. Don't
expose the UI with Tailscale Funnel.

The installer sets it up: `--tailscale-cert` (an interactive run on
such a node also asks once). It checks the steps below for you, refuses
rather than take the permission from another service, and prints the
`ts.net` URL once the certificate is served. `--no-tailscale-cert` and
uninstall undo it. To do it by hand instead:

`tailscaled` hands certificates only to root or to the one user named
in its `TS_PERMIT_CERT_UID`. If that variable is already set for another
service (a web server, say), these steps would take the permission away
from it; stop and resolve that first:

```bash
systemctl show tailscaled -p Environment
grep TS_PERMIT_CERT_UID /etc/default/tailscaled
```

Grant it to `glidex-ui` (restarting `tailscaled` drops the tailnet
connection for a few seconds):

```bash
sudo mkdir -p /etc/systemd/system/tailscaled.service.d
printf '[Service]\nEnvironment=TS_PERMIT_CERT_UID=glidex-ui\n' |
  sudo tee /etc/systemd/system/tailscaled.service.d/50-glidex-cert.conf
sudo systemctl daemon-reload
sudo systemctl restart tailscaled
```

Then turn it on in the UI:

```bash
sudo systemctl edit glidex-ui
```

```ini
[Service]
Environment=GLIDEX_UI_TLS_TAILSCALE=on
```

```bash
sudo systemctl restart glidex-ui
journalctl -u glidex-ui -f    # "Tailscale certificate" with its fingerprint and expiry
```

The first certificate can take a minute to be issued; until then, and
whenever `tailscaled` can't provide one, the ts.net name gets the UI's
usual certificate and the log says why. The UI asks `tailscaled` every
six hours, so renewals happen in place, without a restart. Connections
served the Tailscale certificate get `Strict-Transport-Security` with a
one-day lifetime.

To turn it off, remove the line from the drop-in and restart the UI; to
also revoke the permission, delete `50-glidex-cert.conf` and restart
`tailscaled`.

## Plain HTTP

`"tls": "off"` (API) and `GLIDEX_UI_TLS=off` (UI) serve plain HTTP, and
are refused unless every listener is a loopback address:

```json
{ "tls": "off", "listen": ["127.0.0.1:8841", "[::1]:8841"] }
```

Use this only behind something on the same host that terminates TLS.
On its HTTPS port the web UI answers a plain-HTTP request with a
redirect to `https://`.

## Client trust

### Browsers

With a CA-issued certificate, browsers need nothing. With the
self-signed one, users compare the fingerprint once and accept it.

### gxctl

On the host itself, `gxctl` uses the Unix socket and needs no
certificate. Over TCP to a loopback address it trusts the published
`/run/glidex-cp/tls.crt` automatically.

From another machine, `gxctl` trusts the system's CA store. For a
self-signed certificate, either:

- copy the host's `/run/glidex-cp/tls.crt` (it is public) and point
  `GLIDEX_CA_CERT` at it:

  ```bash
  export GLIDEX_CA_CERT=~/glidex-lab.crt
  gxctl --url https://glidex.example.org:8841 login --oidc
  ```

- or let a login profile pin the certificate. `gxctl auth login` shows
  the fingerprint of a certificate it doesn't trust and asks whether to
  trust exactly that one; compare it with the one the control plane
  printed. Non-interactively, pass the fingerprint you checked:

  ```bash
  gxctl auth login --url https://glidex.example.org:8841 --profile lab \
    --pin sha256/<fingerprint> --oidc
  ```

  A pin trusts that one certificate; dates and the host name are still
  checked. When the certificate changes, `gxctl` refuses to connect
  rather than ask again. Once you have confirmed the new fingerprint
  through another channel:

  ```bash
  gxctl auth login --profile lab --pin sha256/<new-fingerprint> --rebind
  ```

  `gxctl auth trust list` shows a profile's pins and CA, `gxctl auth
  trust fetch` compares the fingerprint the server reports with the
  certificate it presents.

Prefer a CA-issued certificate, or a pin, over any option that turns
verification off. See the [gxctl reference](../reference/gxctl.md) for
login profiles.

### API clients

Give clients the certificate to trust, for example with `curl`:

```bash
curl --cacert glidex-lab.crt -H "Authorization: Bearer $GLIDEX_TOKEN" \
  https://glidex.example.org:8841/auth/whoami
```

### Clusters

Nodes of a cluster talk to each other on port 8842 with mutual TLS under
the cluster's own CA, which Glidex manages. That is separate from the
certificates on this page; see [Clusters](clusters.md).
