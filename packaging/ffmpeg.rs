//! Prepare the media tools pinned by the Flatpak FFmpeg module.

use serde_json::Value;
use std::{
    env,
    error::Error,
    fs,
    path::{
        Path,
        PathBuf,
    },
    process::Command,
};

const RELEASE_DOWNLOAD_URL: &str = "https://github.com/LizardByte/build-deps/releases/download/";
const FLATPAK_MODULE: &str = include_str!("linux/flatpak/modules/ffmpeg.json");

type BuildResult<T> = Result<T, Box<dyn Error>>;

pub fn package_platform(target: &str) -> Option<&'static str> {
    match target {
        "x86_64-unknown-linux-musl" => Some("Alpine-x86_64"),
        "aarch64-unknown-linux-musl" => Some("Alpine-aarch64"),
        "x86_64-unknown-linux-gnu" => Some("Linux-x86_64"),
        "aarch64-unknown-linux-gnu" => Some("Linux-aarch64"),
        "powerpc64le-unknown-linux-gnu" => Some("Linux-ppc64le"),
        "x86_64-unknown-freebsd" => Some("FreeBSD-amd64"),
        "x86_64-apple-darwin" => Some("Darwin-x86_64"),
        "aarch64-apple-darwin" => Some("Darwin-arm64"),
        "x86_64-pc-windows-msvc" | "x86_64-pc-windows-gnu" => Some("Windows-AMD64"),
        "aarch64-pc-windows-msvc" | "aarch64-pc-windows-gnullvm" => Some("Windows-ARM64"),
        _ => None,
    }
}

// IDEs can inherit PATH before Windows system tools were added to it.
fn tool_command(program: &str) -> Command {
    #[cfg(windows)]
    if let Some(directory) = env::var_os("SystemRoot") {
        // Git Bash tar treats drive-letter archive paths as remote hosts.
        let path = Path::new(&directory)
            .join("System32")
            .join(format!("{program}.exe"));
        if path.is_file() {
            return Command::new(path);
        }
    }

    Command::new(program)
}

/// Read the release shared by the Flatpak sources that Renovate updates.
fn release_tag(manifest: &str) -> BuildResult<String> {
    let manifest: Value = serde_json::from_str(manifest)?;
    let sources = manifest["sources"]
        .as_array()
        .ok_or("Missing Flatpak FFmpeg sources")?;
    let mut release = None;
    for source in sources {
        let url = source["url"].as_str().ok_or("Missing Flatpak FFmpeg URL")?;
        let (tag, _) = url
            .strip_prefix(RELEASE_DOWNLOAD_URL)
            .and_then(|path| path.split_once('/'))
            .filter(|(tag, archive)| {
                tag.starts_with('v')
                    && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
                    && archive.ends_with("-ffmpeg-tools.tar.gz")
            })
            .ok_or_else(|| format!("Invalid build-deps FFmpeg tools URL: {url}"))?;
        if release.is_some_and(|previous| previous != tag) {
            return Err("Flatpak FFmpeg sources must use the same build-deps release".into());
        }
        release = Some(tag);
    }
    release
        .map(str::to_owned)
        .ok_or_else(|| "Missing Flatpak FFmpeg sources".into())
}

fn run(command: &mut Command) -> BuildResult<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    if !command
        .status()
        .map_err(|error| format!("Could not execute {program}: {error}"))?
        .success()
    {
        return Err(
            format!("{program} failed while preparing the build-deps media package").into(),
        );
    }
    Ok(())
}

fn has_tools(
    directory: &Path,
    extension: &str,
) -> bool {
    ["ffmpeg", "ffprobe"].iter().all(|name| {
        directory
            .join("bin")
            .join(format!("{name}{extension}"))
            .is_file()
    }) && directory.join("share/licenses").is_dir()
}

pub fn prepare(
    out_dir: &Path,
    target: &str,
) -> BuildResult<Option<PathBuf>> {
    for variable in [
        "KOKO_FFMPEG_ROOT",
        "KOKO_SKIP_FFMPEG_DOWNLOAD",
        "CARGO_NET_OFFLINE",
    ] {
        println!("cargo:rerun-if-env-changed={variable}");
    }
    if env::var("KOKO_SKIP_FFMPEG_DOWNLOAD").as_deref() == Ok("1") {
        return Ok(None);
    }
    let extension = if target.contains("windows") { ".exe" } else { "" };
    if let Some(directory) = env::var_os("KOKO_FFMPEG_ROOT") {
        let directory = fs::canonicalize(directory)?;
        if !has_tools(&directory, extension) {
            return Err(
                "KOKO_FFMPEG_ROOT must contain bin/ffmpeg, bin/ffprobe, and share/licenses for \
                 the target"
                    .into(),
            );
        }
        return Ok(Some(directory));
    }
    let platform = package_platform(target).ok_or_else(|| {
        format!(
            "No build-deps media package for {target}; set KOKO_FFMPEG_ROOT or \
             KOKO_SKIP_FFMPEG_DOWNLOAD=1"
        )
    })?;

    let tag = release_tag(FLATPAK_MODULE)?;
    let package_dir = out_dir.join(format!("ffmpeg-tools-{tag}")).join(platform);
    let root = package_dir.join("ffmpeg");
    if !has_tools(&root, extension) {
        fs::create_dir_all(&package_dir)?;
        let archive_name = format!("{platform}-ffmpeg-tools.tar.gz");
        let archive = package_dir.join(&archive_name);
        if !archive.is_file() {
            if env::var("CARGO_NET_OFFLINE").as_deref() == Ok("true") {
                return Err(format!(
                    "No cached build-deps package for {tag}/{platform}; set KOKO_FFMPEG_ROOT for \
                     an offline build"
                )
                .into());
            }
            let url = format!("{RELEASE_DOWNLOAD_URL}{tag}/{archive_name}");
            let partial = package_dir.join(format!("{archive_name}.part"));
            eprintln!("Downloading media tools from build-deps tag {tag} for {platform}");
            run(tool_command("curl")
                .args([
                    "--fail",
                    "--location",
                    "--retry",
                    "3",
                    "--max-time",
                    "300",
                    &url,
                    "--output",
                ])
                .arg(&partial))?;
            fs::rename(partial, &archive)?;
        }
        run(tool_command("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(&package_dir))?;
        if !has_tools(&root, extension) {
            return Err(
                "The build-deps archive did not contain the expected media tools and licenses"
                    .into(),
            );
        }
    }
    Ok(Some(root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_target_packages_independently_of_the_host() {
        for (target, expected) in [
            ("x86_64-unknown-linux-musl", "Alpine-x86_64"),
            ("aarch64-unknown-linux-musl", "Alpine-aarch64"),
            ("x86_64-unknown-linux-gnu", "Linux-x86_64"),
            ("aarch64-unknown-linux-gnu", "Linux-aarch64"),
            ("powerpc64le-unknown-linux-gnu", "Linux-ppc64le"),
            ("x86_64-unknown-freebsd", "FreeBSD-amd64"),
            ("x86_64-apple-darwin", "Darwin-x86_64"),
            ("aarch64-apple-darwin", "Darwin-arm64"),
            ("x86_64-pc-windows-msvc", "Windows-AMD64"),
            ("aarch64-pc-windows-msvc", "Windows-ARM64"),
        ] {
            assert_eq!(package_platform(target), Some(expected));
        }
        assert_eq!(package_platform("aarch64-linux-android"), None);
    }

    fn flatpak_manifest(
        x86_tag: &str,
        arm_tag: &str,
    ) -> String {
        let x86_url = format!("{RELEASE_DOWNLOAD_URL}{x86_tag}/Linux-x86_64-ffmpeg-tools.tar.gz");
        let arm_url = format!("{RELEASE_DOWNLOAD_URL}{arm_tag}/Linux-aarch64-ffmpeg-tools.tar.gz");
        serde_json::json!({ "sources": [{ "url": x86_url }, { "url": arm_url }] }).to_string()
    }

    #[test]
    fn reads_the_shared_release_from_the_flatpak_manifest() {
        let manifest = flatpak_manifest("v2026.1.1", "v2026.1.1");
        assert_eq!(release_tag(&manifest).unwrap(), "v2026.1.1");
        assert!(release_tag(FLATPAK_MODULE).is_ok());
    }

    #[test]
    fn rejects_different_releases_across_flatpak_sources() {
        let manifest = flatpak_manifest("v2026.1.1", "v2026.1.2");
        assert!(
            release_tag(&manifest)
                .unwrap_err()
                .to_string()
                .contains("same build-deps release")
        );
    }

    #[cfg(windows)]
    #[test]
    fn finds_windows_build_tools_with_incomplete_path() {
        const CHILD_ENV: &str = "KOKO_TEST_WINDOWS_TOOLS_WITHOUT_PATH";
        if env::var(CHILD_ENV).as_deref() != Ok("1") {
            let directory = env::temp_dir().join(format!("koko-tool-path-{}", std::process::id()));
            fs::create_dir(&directory).unwrap();
            for program in ["curl", "tar"] {
                fs::write(directory.join(format!("{program}.exe")), b"PATH fixture").unwrap();
            }
            for path in [
                "",
                directory.to_str().unwrap(),
            ] {
                let output = Command::new(env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "tests::finds_windows_build_tools_with_incomplete_path",
                        "--nocapture",
                    ])
                    .env("PATH", path)
                    .env(CHILD_ENV, "1")
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            fs::remove_dir_all(directory).unwrap();
            return;
        }
        for program in ["curl", "tar"] {
            let native = PathBuf::from(env::var_os("SystemRoot").unwrap())
                .join("System32")
                .join(format!("{program}.exe"));
            let mut command = tool_command(program);
            assert_eq!(command.get_program(), native.as_os_str());
            run(command.arg("--version")).unwrap();
        }
    }
}
