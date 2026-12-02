# Environment Variables

axum-conf supports environment variable substitution in TOML configuration files. This keeps secrets out of your configuration files and enables environment-specific values.

## Basic Syntax

Use double curly braces to reference environment variables:

```toml
[database]
url = "{{ DATABASE_URL }}"
```

When loaded, `{{ DATABASE_URL }}` is replaced with the value of the `DATABASE_URL` environment variable.

## Whitespace Handling

Whitespace inside the braces is ignored:

```toml
# All of these are equivalent
url = "{{DATABASE_URL}}"
url = "{{ DATABASE_URL }}"
url = "{{  DATABASE_URL  }}"
```

## Multiple Variables

You can use multiple variables in a single value:

```toml
[database]
url = "postgres://{{ DB_USER }}:{{ DB_PASSWORD }}@{{ DB_HOST }}:{{ DB_PORT }}/{{ DB_NAME }}"
```

With environment:
```bash
export DB_USER=myuser
export DB_PASSWORD=secret
export DB_HOST=localhost
export DB_PORT=5432
export DB_NAME=mydb
```

Results in:
```
postgres://myuser:secret@localhost:5432/mydb
```

## Common Patterns

### Database Credentials

```toml
[database]
url = "{{ DATABASE_URL }}"
```

```bash
export DATABASE_URL="postgres://user:password@host:5432/database"
```

### OIDC Secrets

```toml
[http.oidc]
issuer_url = "https://keycloak.example.com/realms/myrealm"  # realm unset: issuer_url used verbatim
client_id = "my-service"
client_secret = "{{ OIDC_CLIENT_SECRET }}"
audiences = ["my-service"]
```

```bash
export OIDC_CLIENT_SECRET="your-client-secret-here"
```

### API Keys

```toml
[[http.basic_auth.api_keys]]
key = "{{ SERVICE_API_KEY }}"
name = "external-service"
```

```bash
export SERVICE_API_KEY="sk-xxxxxxxxxxxx"
```

### OpenTelemetry Endpoint

```toml
[logging.opentelemetry]
endpoint = "{{ OTEL_EXPORTER_OTLP_ENDPOINT }}"
service_name = "my-service"
```

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT="http://tempo:4317"
```

## Missing Variables

An unset variable is an **error**. Loading fails with a configuration error that lists
**every** missing variable with its line and column, so one run shows everything to fix:

```text
2 configuration placeholder errors:
  - DATABASE_URL (line 2, column 8): environment variable is not set (...)
  - OIDC_CLIENT_SECRET (line 30, column 18): environment variable is not set (...)
```

Make a variable optional explicitly:

```toml
[http]
bind_addr = "{{ BIND_ADDR | "0.0.0.0" }}"   # default used when BIND_ADDR is unset
bind_port = {{ PORT:int | 3000 }}           # bare defaults work too
metrics_route = "/metrics{{ SUFFIX? }}"      # optional: unset becomes ""
```

Defaults are double-quoted (with `\"` and `\\` escapes) or a bare token. `?` is only allowed
inside a string, since an empty bare value is not valid TOML.

> **Upgrading from 0.8.** Before 0.9 an unset variable silently became `""`. Add a default or
> `?` where that was intended. As a temporary escape hatch, `AXUM_CONF_LEGACY_PLACEHOLDERS=1`
> restores the old behaviour with a deprecation warning; it will be removed in 0.10.

## Typed Placeholders

A placeholder in a bare position (not inside quotes) must be a single TOML scalar: an
integer, float, boolean or datetime. Annotate the type to have it checked:

| Syntax | Accepts | Inserted as |
| --- | --- | --- |
| `{{ PORT:int }}` | a TOML integer | the integer |
| `{{ RATIO:float }}` | a float or integer | a float (`2` becomes `2.0`) |
| `{{ DEBUG:bool }}` | `true` / `false` | the boolean |
| `{{ NAME:str }}` | any text | in a bare position, a quoted, escaped string |

```toml
[http]
bind_port = {{ PORT:int }}             # PORT=80a  →  "PORT (line 2, column 13): value is not a valid int"
max_requests_per_sec = {{ RPS:int | 100 }}
```

Types are checked inside strings too (`"{{ PORT:int }}"` must still hold an integer).

## Safety Rules

Substitution understands TOML, so a value can never add keys or tables:

- **Comments are skipped.** `# token = {{ TOKEN }}` is left untouched, even when `TOKEN` is
  unset or holds a newline.
- **Basic strings** (`"..."`, `"""..."""`): the value is TOML-escaped (`"`, `\`, newlines and
  control characters).
- **Literal strings** (`'...'`, `'''...'''`): literal strings have no escapes, so a value that
  contains a `'` (or a newline in `'...'`) is rejected. Use a basic string instead.
- **Bare values**: must be a single scalar, as above.
- **Keys and table headers** may not contain placeholders.
- **Substitution is a single pass**: a value containing `{{ OTHER }}` is inserted literally.
- **Values never appear in error messages.**

A `{{` that is not followed by an upper-case name is ordinary text. Once a name is seen the
placeholder must be well formed, so `{{ PORT:integer }}` is reported instead of left in place.

## Checking a File Without Loading It

The scanner and a dry run are public, so tools such as a `check-config` command need no lexer
of their own:

```rust
use axum_conf::{Config, placeholders::{placeholders, dry_run}};

let text = std::fs::read_to_string("config/prod.toml")?;

// Every placeholder with its name, line/column, context, type and fallback.
for p in placeholders(&text)? {
    println!("{} at {}:{} ({}, {})", p.name, p.line, p.column, p.context, p.ty);
}

// How each one would resolve, without the values.
let report = dry_run(&text, |name| std::env::var(name).ok());

// Placeholders *and* structure. With no environment (e.g. in CI), type-correct
// stand-ins are used so the shape is still checked.
let check = Config::<()>::check_toml(&text, |name| std::env::var(name).ok());
if !check.is_ok() {
    eprintln!("{:?}", check);
}
```

## Kubernetes Integration

### Using ConfigMaps and Secrets

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: my-service-config
data:
  prod.toml: |
    [http]
    bind_addr = "0.0.0.0"
    bind_port = 8080
    max_payload_size_bytes = "32KiB"

    [database]
    url = "{{ DATABASE_URL }}"

    [logging]
    format = "json"
---
apiVersion: v1
kind: Secret
metadata:
  name: my-service-secrets
type: Opaque
stringData:
  DATABASE_URL: "postgres://user:password@db:5432/mydb"
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: my-service
spec:
  template:
    spec:
      containers:
      - name: app
        image: my-service:latest
        env:
        - name: RUST_ENV
          value: "prod"
        - name: DATABASE_URL
          valueFrom:
            secretKeyRef:
              name: my-service-secrets
              key: DATABASE_URL
        volumeMounts:
        - name: config
          mountPath: /app/config
      volumes:
      - name: config
        configMap:
          name: my-service-config
```

### Using External Secrets

With External Secrets Operator:

```yaml
apiVersion: external-secrets.io/v1beta1
kind: ExternalSecret
metadata:
  name: my-service-secrets
spec:
  refreshInterval: 1h
  secretStoreRef:
    name: vault-backend
    kind: ClusterSecretStore
  target:
    name: my-service-secrets
  data:
  - secretKey: DATABASE_URL
    remoteRef:
      key: secret/my-service
      property: database_url
  - secretKey: OIDC_CLIENT_SECRET
    remoteRef:
      key: secret/my-service
      property: oidc_secret
```

## Docker Compose

```yaml
version: '3.8'
services:
  app:
    build: .
    environment:
      - RUST_ENV=dev
      - DATABASE_URL=postgres://postgres:postgres@db:5432/app
      - OIDC_CLIENT_SECRET=dev-secret
    volumes:
      - ./config:/app/config
    depends_on:
      - db

  db:
    image: postgres:16
    environment:
      POSTGRES_PASSWORD: postgres
      POSTGRES_DB: app
```

## Local Development

Create a `.env` file (add to `.gitignore`):

```bash
# .env
DATABASE_URL=postgres://localhost:5432/myapp
OIDC_CLIENT_SECRET=dev-secret-not-for-production
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4317
```

Load before running:

```bash
# Using direnv (recommended)
echo 'dotenv' > .envrc
direnv allow

# Or source manually
source .env && RUST_ENV=dev cargo run

# Or use env command
env $(cat .env | xargs) RUST_ENV=dev cargo run
```

## Security Best Practices

1. **Never commit secrets** - Use `.gitignore` for `.env` files
2. **Use Kubernetes Secrets** - Not ConfigMaps for sensitive data
3. **Rotate credentials** - Environment variables make rotation easier
4. **Validate early** - Missing vars cause validation errors at startup
5. **Use secret managers** - HashiCorp Vault, AWS Secrets Manager, etc.

## Debugging

To see what configuration was loaded (without secrets):

```rust
let config = Config::default();
// Config implements Debug but Sensitive<T> hides values
tracing::debug!(?config, "Loaded configuration");
```

The `Sensitive<T>` wrapper ensures secrets are not logged.

## Next Steps

- [TOML Reference](toml-reference.md) - Complete configuration schema
- [Kubernetes Deployment](../kubernetes/deployment.md) - Full deployment example
