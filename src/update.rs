use std::{
    env, fs,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::Client;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const RELEASE_BASE_URL: &str = "https://github.com/0xsyncroot/open-sniper/releases/latest/download";
const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/0xsyncroot/open-sniper/releases/latest";
const VERSION_ASSET: &str = "open-sniper-version.txt";
const MAX_VERSION_BYTES: usize = 128;
const MAX_BINARY_BYTES: usize = 100 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default)]
pub struct UpgradeOptions {
    pub check: bool,
    pub force: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReplaceOutcome {
    #[cfg(unix)]
    Immediate,
    #[cfg(windows)]
    ScheduledAfterExit,
}

#[derive(Debug, Deserialize)]
struct LatestRelease {
    tag_name: String,
}

pub async fn run(options: UpgradeOptions) -> Result<()> {
    let current_version = env!("CARGO_PKG_VERSION");
    let asset = platform_asset()?;
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .tcp_nodelay(true)
        .build()
        .context("build updater HTTP client")?;
    let latest_version = download_latest_version(&client).await?;
    let latest_version = validate_version(latest_version.trim())?;
    let current_version_parsed =
        Version::parse(current_version).context("parse installed version")?;

    println!("Installed: v{current_version}");
    println!("Latest:    v{latest_version}");
    if options.check {
        if current_version_parsed > latest_version {
            println!("LOCAL VERSION IS NEWER");
        } else if current_version_parsed == latest_version {
            println!("UP TO DATE");
        } else {
            println!("UPDATE AVAILABLE");
        }
        return Ok(());
    }
    if current_version_parsed > latest_version {
        println!("LOCAL VERSION IS NEWER; refusing to downgrade.");
        return Ok(());
    }
    if current_version_parsed == latest_version && !options.force {
        println!("UP TO DATE");
        return Ok(());
    }

    let checksum_name = format!("{asset}.sha256");
    let binary_url = format!("{RELEASE_BASE_URL}/{asset}");
    let checksum_url = format!("{RELEASE_BASE_URL}/{checksum_name}");
    let (binary, checksum_text) = tokio::try_join!(
        download_bytes(&client, &binary_url, MAX_BINARY_BYTES),
        download_text(&client, &checksum_url, 512,),
    )?;
    verify_checksum(asset, &binary, &checksum_text)?;

    let executable = env::current_exe().context("resolve current executable")?;
    let latest_version = latest_version.to_string();
    let outcome = replace_executable(&executable, &binary, &latest_version)?;
    match outcome {
        #[cfg(unix)]
        ReplaceOutcome::Immediate => println!("UPGRADED: v{current_version} -> v{latest_version}"),
        #[cfg(windows)]
        ReplaceOutcome::ScheduledAfterExit => {
            println!("UPGRADE SCHEDULED: v{current_version} -> v{latest_version}");
            println!("The Windows binary will be replaced immediately after this process exits.");
        }
    }
    println!("Binary: {}", executable.display());
    println!("Configuration, secrets and telemetry were not modified.");
    Ok(())
}

async fn download_latest_version(client: &Client) -> Result<String> {
    let asset_url = format!("{RELEASE_BASE_URL}/{VERSION_ASSET}");
    if let Ok(version) = download_text(client, &asset_url, MAX_VERSION_BYTES).await {
        return Ok(version);
    }
    let release: LatestRelease = client
        .get(LATEST_RELEASE_API)
        .header("user-agent", "open-sniper-updater")
        .send()
        .await
        .context("query latest GitHub release")?
        .error_for_status()
        .context("latest GitHub release is unavailable")?
        .json()
        .await
        .context("decode latest GitHub release")?;
    Ok(release.tag_name)
}

fn platform_asset() -> Result<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("linux", "x86_64") => Ok("open-sniper-x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Ok("open-sniper-aarch64-unknown-linux-musl"),
        ("macos", "x86_64") => Ok("open-sniper-x86_64-apple-darwin"),
        ("macos", "aarch64") => Ok("open-sniper-aarch64-apple-darwin"),
        ("windows", "x86_64") => Ok("open-sniper-x86_64-pc-windows-msvc.exe"),
        (os, arch) => bail!(
            "self-upgrade is not packaged for {os}/{arch}; use a supported Linux x86_64/aarch64, macOS Intel/Apple Silicon, or Windows x64 release"
        ),
    }
}

async fn download_text(client: &Client, url: &str, limit: usize) -> Result<String> {
    let bytes = download_bytes(client, url, limit).await?;
    String::from_utf8(bytes).context("release metadata is not UTF-8")
}

async fn download_bytes(client: &Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("download {url}"))?
        .error_for_status()
        .with_context(|| format!("release asset unavailable at {url}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("release asset exceeds {limit} bytes");
    }
    let mut output = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("read release asset")?;
        if output.len().saturating_add(chunk.len()) > limit {
            bail!("release asset exceeds {limit} bytes");
        }
        output.extend_from_slice(&chunk);
    }
    Ok(output)
}

fn validate_version(value: &str) -> Result<Version> {
    let value = value.strip_prefix('v').unwrap_or(value);
    if value.is_empty() || value.len() > 64 {
        bail!("invalid release version metadata");
    }
    Version::parse(value).context("invalid release semantic version")
}

fn verify_checksum(asset: &str, binary: &[u8], checksum_text: &str) -> Result<()> {
    let mut fields = checksum_text.split_whitespace();
    let expected = fields.next().context("checksum file is empty")?;
    let filename = fields
        .next()
        .context("checksum file has no asset filename")?
        .trim_start_matches('*');
    if fields.next().is_some() || filename != asset {
        bail!("checksum file does not describe the expected asset {asset}");
    }
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("checksum file contains an invalid SHA-256 digest");
    }
    let actual = hex::encode(Sha256::digest(binary));
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("release checksum mismatch: expected {expected}, got {actual}");
    }
    Ok(())
}

#[cfg(unix)]
fn replace_executable(
    executable: &Path,
    binary: &[u8],
    expected_version: &str,
) -> Result<ReplaceOutcome> {
    let directory = executable
        .parent()
        .context("current executable has no parent directory")?;
    let temporary = temporary_path(directory);
    let result = (|| -> Result<ReplaceOutcome> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&temporary)
            .with_context(|| {
                format!(
                    "create {}; rerun with sudo if {} is not writable",
                    temporary.display(),
                    directory.display()
                )
            })?;
        file.write_all(binary)
            .context("write downloaded executable")?;
        file.sync_all().context("sync downloaded executable")?;
        drop(file);

        let output = Command::new(&temporary)
            .arg("--version")
            .output()
            .context("execute downloaded binary for validation")?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success()
            || !stdout
                .split_whitespace()
                .any(|word| word == expected_version)
        {
            bail!(
                "downloaded binary failed version validation: expected v{expected_version}, got {}",
                stdout.trim()
            );
        }
        fs::rename(&temporary, executable).with_context(|| {
            format!(
                "atomically replace {}; rerun with sudo if the file is protected",
                executable.display()
            )
        })?;
        sync_directory(directory)?;
        Ok(ReplaceOutcome::Immediate)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(windows)]
fn replace_executable(
    executable: &Path,
    binary: &[u8],
    expected_version: &str,
) -> Result<ReplaceOutcome> {
    let directory = executable
        .parent()
        .context("current executable has no parent directory")?;
    let temporary = temporary_path(directory).with_extension("exe");
    let script = temporary_path(directory).with_extension("ps1");
    let result = (|| -> Result<ReplaceOutcome> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| {
                format!(
                    "create {}; rerun from an elevated PowerShell if {} is not writable",
                    temporary.display(),
                    directory.display()
                )
            })?;
        file.write_all(binary)
            .context("write downloaded executable")?;
        file.sync_all().context("sync downloaded executable")?;
        drop(file);
        validate_candidate(&temporary, expected_version)?;

        let temporary_ps = powershell_literal(&temporary);
        let executable_ps = powershell_literal(executable);
        let body = format!(
            "$ErrorActionPreference = 'Stop'\n\
             try {{\n\
               Wait-Process -Id {} -ErrorAction SilentlyContinue\n\
               Move-Item -LiteralPath '{}' -Destination '{}' -Force\n\
             }} finally {{\n\
               Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue\n\
             }}\n",
            std::process::id(),
            temporary_ps,
            executable_ps
        );
        fs::write(&script, body).context("write Windows upgrade helper")?;
        Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .spawn()
            .context("start Windows upgrade helper")?;
        Ok(ReplaceOutcome::ScheduledAfterExit)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
        let _ = fs::remove_file(&script);
    }
    result
}

#[cfg(not(any(unix, windows)))]
fn replace_executable(
    _executable: &Path,
    _binary: &[u8],
    _expected_version: &str,
) -> Result<ReplaceOutcome> {
    bail!("self-upgrade is unsupported on this operating system")
}

fn temporary_path(directory: &Path) -> PathBuf {
    directory.join(format!(".open-sniper.upgrade-{}", std::process::id()))
}

#[cfg(windows)]
fn powershell_literal(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

#[cfg(windows)]
fn validate_candidate(path: &Path, expected_version: &str) -> Result<()> {
    let output = Command::new(path)
        .arg("--version")
        .output()
        .context("execute downloaded binary for validation")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success()
        || !stdout
            .split_whitespace()
            .any(|word| word == expected_version)
    {
        bail!(
            "downloaded binary failed version validation: expected v{expected_version}, got {}",
            stdout.trim()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn sync_directory(directory: &Path) -> Result<()> {
    fs::File::open(directory)
        .and_then(|file| file.sync_all())
        .context("sync executable directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_release_versions() {
        assert_eq!(validate_version("v0.4.0").unwrap(), Version::new(0, 4, 0));
        assert_eq!(
            validate_version("1.2.3-rc.1").unwrap().to_string(),
            "1.2.3-rc.1"
        );
        assert!(validate_version("../../binary").is_err());
        assert!(validate_version("").is_err());
    }

    #[test]
    fn checksum_is_bound_to_asset_name_and_content() {
        let bytes = b"static binary";
        let hash = hex::encode(Sha256::digest(bytes));
        let asset = "open-sniper-x86_64-unknown-linux-musl";
        verify_checksum(asset, bytes, &format!("{hash}  {asset}\n")).unwrap();
        assert!(verify_checksum(asset, b"changed", &format!("{hash}  {asset}\n")).is_err());
        assert!(verify_checksum(asset, bytes, &format!("{hash}  wrong-name\n")).is_err());
    }
}
