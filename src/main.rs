use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use wasix_cargo_registry::auth::{generate_token, parse_token_hash, TokenHash};
use wasix_cargo_registry::routes::{router, AppState};
use wasix_cargo_registry::storage::{LocalStorage, S3Storage, Storage};

/// Overlay cargo registry: serves WASIX crate forks, redirects everything
/// else to crates.io.
#[derive(Parser)]
#[command(
    name = "wasix-cargo-registry",
    version,
    about,
    subcommand_negates_reqs = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    serve: ServeArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Generate a publish token and its SHA-256 hash.
    ///
    /// The token goes into the publisher's CI secrets (e.g. a GitHub Actions
    /// secret consumed as CARGO_REGISTRIES_WASIX_TOKEN); the hash goes into
    /// the server's --auth-token-hashes configuration (e.g. a Wasmer Edge app
    /// secret). The server never stores or sees the plaintext token at rest.
    GenerateToken,

    /// Manage shadow limits on a running registry.
    ///
    /// A shadow limit for a crate makes fork builds authoritative only below
    /// the given version: upstream (crates.io) releases at or above it show
    /// through the overlay again. Set it to the first upstream release with
    /// native WASIX support, so newer releases don't require redundant fork
    /// builds.
    #[command(subcommand)]
    ShadowLimit(ShadowLimitCmd),
}

#[derive(Subcommand)]
enum ShadowLimitCmd {
    /// Set the limit: fork builds shadow upstream below LIMIT.
    Set {
        /// Crate name
        name: String,
        /// First upstream version that works on WASIX (e.g. 0.17.0);
        /// everything below it stays shadowed by fork builds
        limit: semver::Version,
        #[command(flatten)]
        conn: RegistryConn,
    },
    /// Remove the limit (back to full shadowing).
    Clear {
        /// Crate name
        name: String,
        #[command(flatten)]
        conn: RegistryConn,
    },
    /// List all configured shadow limits.
    List {
        #[command(flatten)]
        conn: RegistryConn,
    },
}

#[derive(clap::Args)]
struct RegistryConn {
    /// Base URL of the registry to administer
    #[arg(long, env = "REGISTRY_URL")]
    registry_url: String,

    /// Publish token (same one cargo publish uses). Required for mutations.
    #[arg(long, env = "REGISTRY_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum StorageKind {
    Local,
    S3,
}

#[derive(Parser)]
struct ServeArgs {
    /// Address to listen on
    #[arg(long, env = "REGISTRY_LISTEN_ADDR", default_value = "0.0.0.0:8000")]
    listen_addr: String,

    /// External base URL of the registry, used in config.json
    #[arg(long, env = "REGISTRY_BASE_URL", required = true)]
    base_url: Option<String>,

    /// Comma-separated SHA-256 hashes of accepted publish tokens, as printed
    /// by `generate-token`. When empty, publish/yank are disabled.
    #[arg(
        long,
        env = "REGISTRY_AUTH_TOKEN_HASHES",
        value_delimiter = ',',
        value_parser = parse_token_hash_arg
    )]
    auth_token_hashes: Vec<TokenHash>,

    /// Base URL of the upstream sparse index (passthrough redirects and
    /// shadow-limit merges)
    #[arg(
        long,
        env = "REGISTRY_CRATES_IO_INDEX",
        default_value = "https://index.crates.io"
    )]
    crates_io_index_url: String,

    /// Storage backend
    #[arg(long, env = "REGISTRY_STORAGE", value_enum, default_value = "local")]
    storage: StorageKind,

    /// Root directory for the local storage backend
    #[arg(long, env = "REGISTRY_STORAGE_PATH", default_value = "./data")]
    storage_path: PathBuf,

    /// S3 endpoint URL (s3 backend)
    #[arg(long, env = "REGISTRY_S3_ENDPOINT", required_if_eq("storage", "s3"))]
    s3_endpoint: Option<String>,

    /// S3 region (s3 backend)
    #[arg(long, env = "REGISTRY_S3_REGION", required_if_eq("storage", "s3"))]
    s3_region: Option<String>,

    /// S3 bucket name (s3 backend)
    #[arg(long, env = "REGISTRY_S3_BUCKET", required_if_eq("storage", "s3"))]
    s3_bucket: Option<String>,

    /// S3 access key ID (s3 backend)
    #[arg(
        long,
        env = "REGISTRY_S3_ACCESS_KEY_ID",
        required_if_eq("storage", "s3")
    )]
    s3_access_key_id: Option<String>,

    /// S3 secret access key (s3 backend)
    #[arg(
        long,
        env = "REGISTRY_S3_SECRET_ACCESS_KEY",
        required_if_eq("storage", "s3"),
        hide_env_values = true
    )]
    s3_secret_access_key: Option<String>,
}

fn parse_token_hash_arg(s: &str) -> Result<TokenHash, String> {
    parse_token_hash(s).map_err(|e| format!("{e:#}"))
}

fn build_storage(args: &ServeArgs) -> Result<Storage> {
    match args.storage {
        StorageKind::Local => Ok(Storage::Local(LocalStorage::new(
            args.storage_path.clone(),
        )?)),
        // The s3_* args are enforced by required_if_eq, so unwrap is safe.
        StorageKind::S3 => Ok(Storage::S3(S3Storage::new(
            args.s3_endpoint.as_deref().unwrap(),
            args.s3_region.as_deref().unwrap(),
            args.s3_bucket.as_deref().unwrap(),
            args.s3_access_key_id.as_deref().unwrap(),
            args.s3_secret_access_key.as_deref().unwrap(),
        )?)),
    }
}

fn print_generated_token() -> Result<()> {
    let (token, hash) = generate_token()?;
    println!("token (for the publisher's CI secrets, e.g. CARGO_REGISTRIES_WASIX_TOKEN):");
    println!("  {token}");
    println!();
    println!("sha-256 hash (for the server's REGISTRY_AUTH_TOKEN_HASHES, e.g. a Wasmer Edge app secret):");
    println!("  {hash}");
    println!();
    println!("Store the token now — it cannot be recovered from the hash.");
    Ok(())
}

async fn serve(args: ServeArgs) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    if args.auth_token_hashes.is_empty() {
        tracing::warn!("no auth token hashes configured; publishing is disabled");
    }
    // `required = true` + `subcommand_negates_reqs`: clap guarantees this is
    // Some whenever we're serving.
    let base_url = args.base_url.clone().expect("clap enforces --base-url");

    let state = Arc::new(
        AppState::new(
            build_storage(&args)?,
            base_url.clone(),
            args.auth_token_hashes.clone(),
        )
        .with_upstream_index(&args.crates_io_index_url),
    );

    let listener = tokio::net::TcpListener::bind(&args.listen_addr)
        .await
        .with_context(|| format!("binding {}", args.listen_addr))?;
    tracing::info!(
        "wasix cargo registry listening on {}, base URL {base_url}",
        args.listen_addr
    );
    tracing::info!("index URL for cargo: sparse+{base_url}/");
    tracing::info!("index URL for publishing: sparse+{base_url}/publish/");
    axum::serve(listener, router(state)).await?;
    Ok(())
}

/// Client side of the shadow-limit admin API.
async fn shadow_limit(cmd: ShadowLimitCmd) -> Result<()> {
    fn endpoint(conn: &RegistryConn, name: &str) -> String {
        format!(
            "{}/api/v1/crates/{name}/shadow-limit",
            conn.registry_url.trim_end_matches('/')
        )
    }
    fn token(conn: &RegistryConn) -> Result<&str> {
        conn.token
            .as_deref()
            .context("a token is required (--token or REGISTRY_TOKEN)")
    }
    async fn check(resp: reqwest::Response) -> Result<()> {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("registry returned {status}: {body}");
        }
        Ok(())
    }

    let client = reqwest::Client::new();
    match cmd {
        ShadowLimitCmd::Set { name, limit, conn } => {
            let resp = client
                .put(endpoint(&conn, &name))
                .header("authorization", token(&conn)?)
                .header("content-type", "application/json")
                .body(serde_json::json!({ "limit": limit }).to_string())
                .send()
                .await?;
            check(resp).await?;
            println!("{name}: fork builds shadow upstream below {limit}; upstream versions from {limit} show through");
        }
        ShadowLimitCmd::Clear { name, conn } => {
            let resp = client
                .delete(endpoint(&conn, &name))
                .header("authorization", token(&conn)?)
                .send()
                .await?;
            check(resp).await?;
            println!("{name}: fully shadowed again (fork builds only)");
        }
        ShadowLimitCmd::List { conn } => {
            let url = format!(
                "{}/api/v1/shadow-limits",
                conn.registry_url.trim_end_matches('/')
            );
            let resp = client.get(url).send().await?;
            let status = resp.status();
            let body = resp.text().await?;
            if !status.is_success() {
                anyhow::bail!("registry returned {status}: {body}");
            }
            let limits: std::collections::BTreeMap<String, semver::Version> =
                serde_json::from_str(&body).context("parsing shadow limits")?;
            if limits.is_empty() {
                println!("no shadow limits configured");
            }
            for (name, limit) in limits {
                println!("{name} {limit}");
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::GenerateToken) => print_generated_token(),
        Some(Command::ShadowLimit(cmd)) => shadow_limit(cmd).await,
        None => serve(cli.serve).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Note: clap's env fallbacks read the real process environment, so these
    // tests assume no REGISTRY_* variables are set while running the suite.
    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("wasix-cargo-registry").chain(args.iter().copied()))
    }

    /// Like `parse`, but with the required --base-url filled in.
    fn parse_serve(args: &[&str]) -> Result<Cli, clap::Error> {
        let base = ["--base-url", "https://registry.example.com"];
        parse(&[&base[..], args].concat())
    }

    #[test]
    fn base_url_is_required() {
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn defaults() {
        let cli = parse_serve(&[]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.serve.listen_addr, "0.0.0.0:8000");
        assert_eq!(
            cli.serve.base_url.as_deref(),
            Some("https://registry.example.com")
        );
        assert!(cli.serve.auth_token_hashes.is_empty());
        assert!(cli.serve.storage == StorageKind::Local);
        assert_eq!(cli.serve.storage_path, PathBuf::from("./data"));
    }

    #[test]
    fn s3_storage_requires_all_s3_args() {
        assert!(parse_serve(&["--storage", "s3"]).is_err());
        assert!(parse_serve(&["--storage", "s3", "--s3-endpoint", "http://x"]).is_err());
        let cli = parse_serve(&[
            "--storage",
            "s3",
            "--s3-endpoint",
            "http://x",
            "--s3-region",
            "us-east-1",
            "--s3-bucket",
            "b",
            "--s3-access-key-id",
            "k",
            "--s3-secret-access-key",
            "s",
        ])
        .unwrap();
        assert!(cli.serve.storage == StorageKind::S3);
        // Local storage needs none of them.
        assert!(parse_serve(&["--storage", "local"]).is_ok());
    }

    #[test]
    fn token_hashes_parse_and_reject_plaintext() {
        let hex64 = "a".repeat(64);
        let cli =
            parse_serve(&["--auth-token-hashes", &format!("{hex64},sha256:{hex64}")]).unwrap();
        assert_eq!(cli.serve.auth_token_hashes.len(), 2);
        assert_eq!(cli.serve.auth_token_hashes[0], [0xaa; 32]);

        // A plaintext token where a hash belongs fails at parse time.
        assert!(parse_serve(&["--auth-token-hashes", "wasix_abc123"]).is_err());
        assert!(parse_serve(&["--auth-token-hashes", "deadbeef"]).is_err());
    }

    #[test]
    fn generate_token_subcommand_parses() {
        let cli = parse(&["generate-token"]).unwrap();
        assert!(matches!(cli.command, Some(Command::GenerateToken)));
    }
}
