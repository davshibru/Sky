//! Explicit trusted-project dependency preparation. Never invoked during inference.
use super::{Opts, selection, util};
use sky::container_engine::image_digest;
use sky::json::JsonValue;
use std::fs;
use std::path::Path;
use std::process::Stdio;

pub(super) fn inspect(
    cli: &sky::container_engine::Engine,
    name: &str,
) -> Result<JsonValue, String> {
    let out = cli
        .command()
        .args(["image", "inspect", name])
        .stdin(Stdio::null())
        .output()
        .map_err(|_| "Cannot inspect image")?;
    if !out.status.success() {
        return Err("Image not installed".into());
    }
    let text = std::str::from_utf8(&out.stdout).map_err(|_| "Invalid image inspection")?;
    let rows: JsonValue = sky::json::parse_control(text).map_err(|_| "Invalid image inspection")?;
    Ok(rows
        .as_array()
        .and_then(|rows| rows.first())
        .cloned()
        .unwrap_or(JsonValue::Null))
}

pub(super) fn inspected_digest(row: &JsonValue) -> Result<&str, String> {
    row.get("Id")
        .and_then(JsonValue::as_str)
        .and_then(image_digest)
        .ok_or_else(|| "Invalid inspected image ID".into())
}

/// Remove the random base tag this run created, without ever deleting the
/// pinned base image itself. `image rm` on the final tag of an image deletes
/// the image, so pruning happens only when the image carries at least one tag
/// beyond ours and the removal is guaranteed to be a pure untag. A base image
/// with no other tags keeps this run's tag: leftover evidence is acceptable,
/// destroyed user content is not.
fn prune_base_tag(cli: &sky::container_engine::Engine, tag: &str, image_id: &str) {
    let Ok(row) = inspect(cli, tag) else { return };
    if inspected_digest(&row).ok() != image_id.strip_prefix("sha256:") {
        return;
    }
    let real_tags = row
        .get("RepoTags")
        .and_then(JsonValue::as_array)
        .map(|tags| {
            tags.iter()
                .filter_map(JsonValue::as_str)
                .filter(|name| *name != "<none>:<none>")
                .count()
        })
        .unwrap_or(0);
    if real_tags < 2 {
        return;
    }
    let _ = cli
        .command()
        .args(["image", "rm", tag])
        .stdin(Stdio::null())
        .output();
}

/// Unwind for resources this run creates: the random base tag is pruned on
/// every exit path where that is provably a pure untag, and the partial
/// output tree is removed unless the run completed and published it.
struct Cleanup<'a> {
    cli: &'a sky::container_engine::Engine,
    out: &'a Path,
    image_id: &'a str,
    tag: Option<String>,
    keep: bool,
}
impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        if let Some(tag) = self.tag.take() {
            prune_base_tag(self.cli, &tag, self.image_id);
        }
        if !self.keep {
            let _ = fs::remove_dir_all(self.out);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManifestPlan {
    node: bool,
    rust: bool,
    rust_locked: bool,
    go: bool,
    python_file: Option<&'static str>,
}

fn plan_manifests(has_file: impl Fn(&str) -> bool, unlocked: bool) -> Result<ManifestPlan, String> {
    let node = has_file("package.json");
    let rust = has_file("Cargo.toml");
    let rust_locked = has_file("Cargo.lock");
    let go = has_file("go.mod");
    let python_lock = has_file("requirements.lock");
    let python_req = has_file("requirements.txt");
    let python_file = if python_lock {
        Some("requirements.lock")
    } else if python_req {
        Some("requirements.txt")
    } else {
        None
    };
    if !(node || rust || go || python_file.is_some()) {
        return Err("Missing supported root dependency manifest".into());
    }
    if !unlocked
        && (node && !has_file("package-lock.json")
            || rust && !rust_locked
            || python_file == Some("requirements.txt"))
    {
        return Err("Missing dependency lockfile. Supply --allow-unlocked explicitly".into());
    }
    Ok(ManifestPlan {
        node,
        rust,
        rust_locked,
        go,
        python_file,
    })
}

fn append_runtime_layers(dockerfile: &mut String, plan: &ManifestPlan, with_3d_tools: bool) {
    if plan.rust {
        dockerfile.push_str(if plan.rust_locked {
            "RUN CARGO_HOME=/opt/sky/cargo cargo fetch --locked\n"
        } else {
            "RUN CARGO_HOME=/opt/sky/cargo cargo fetch\n"
        });
    }
    if plan.go {
        dockerfile.push_str("RUN GOMODCACHE=/opt/sky/go-mod go mod download\n");
    }
    if let Some(req_file) = plan.python_file {
        dockerfile.push_str(&format!(
            "RUN umask 022 && python3 -m venv /opt/sky/python-venv && /opt/sky/python-venv/bin/pip install --no-cache-dir -r {req_file}\nENV PATH=\"/opt/sky/python-venv/bin:${{PATH}}\"\n"
        ));
    }
    if with_3d_tools {
        dockerfile.push_str(
            "RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends libgl1 libgl1-mesa-dri libegl1 mesa-utils libxrender1 libxi6 libxxf86vm1 libxfixes3 libsm6 libxkbcommon0 && rm -rf /var/lib/apt/lists/*\nENV LIBGL_ALWAYS_SOFTWARE=1\n",
        );
    }
}

pub fn prepare(base: &Path, opts: &Opts) -> Result<i32, String> {
    let text = sky::contract::read_control_file(&base.join("runtime/engine.json"))?;
    let cfg: JsonValue =
        sky::json::parse_control(&text).map_err(|_| "Invalid engine configuration")?;
    let cli = sky::container_engine::Engine::load(&cfg)?;
    let image_id = cfg
        .get("image_id")
        .and_then(JsonValue::as_str)
        .filter(|id| id.starts_with("sha256:") && image_digest(id).is_some())
        .ok_or("Missing or invalid pinned base image")?;
    let image = cfg
        .get("image")
        .and_then(JsonValue::as_str)
        .ok_or("Missing pinned base reference")?;
    let tag = opts.one("tag").ok_or("Supply --tag sky-NAME:VERSION")?;
    let valid = |s: &str| {
        !s.is_empty()
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    };
    if !tag
        .strip_prefix("sky-")
        .and_then(|s| s.split_once(':'))
        .is_some_and(|(a, b)| valid(a) && valid(b))
    {
        return Err("Invalid owned image tag".into());
    }
    let project = Path::new(opts.one("project").ok_or("Missing --project")?)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let output = Path::new(
        opts.one("output")
            .ok_or("Supply a new --output directory")?,
    );
    let out = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()
        .map_err(|e| e.to_string())?
        .join(output.file_name().ok_or("Invalid output")?);
    if project.starts_with(&out)
        || out.starts_with(&project)
        || out.starts_with(base)
        || base.starts_with(&out)
    {
        return Err("Project, installation and output must be disjoint".into());
    }
    let selected = selection::select(&project, None)?;
    let files = &selected.files;
    let unlocked = opts.flag("allow-unlocked");
    let with_3d_tools = opts.flag("with-3d-tools");
    let plan = plan_manifests(|name| files.contains_key(name), unlocked)?;
    let node = plan.node;

    #[cfg(windows)]
    struct WslBuild {
        _temporary: util::TempDir,
        distro: String,
        context: String,
        iid: String,
        config: String,
    }
    #[cfg(windows)]
    let wsl_build = if let Some(distro) = cli.wsl_distribution() {
        use sky::container_engine::wsl;
        // The installed prefix has a restricted ACL; keep Buildx state outside
        // the build context and inherit that boundary. No user Docker config is used.
        super::install::verify(base)?;
        let temporary = util::TempDir::new_in(base)?;
        let config = wsl::linux_path(distro, temporary.path())?;
        let parent = wsl::linux_path(distro, out.parent().ok_or("Invalid output parent")?)?;
        let context = wsl::linux_path(distro, &out)?;
        let iid = wsl::linux_path(distro, &out.join("build.iid"))?;
        wsl::check_directory(distro, &config, true)?;
        wsl::check_directory(distro, &parent, true)?;
        if Path::new(&context).parent() != Some(Path::new(&parent))
            || Path::new(&iid) != Path::new(&context).join("build.iid")
        {
            return Err("WSL build paths do not resolve consistently".into());
        }
        Some(WslBuild {
            _temporary: temporary,
            distro: distro.into(),
            context,
            iid,
            config,
        })
    } else {
        None
    };
    fs::create_dir(&out).map_err(|e| e.to_string())?;
    util::set_mode(&out, 0o700)?;
    // create_dir is exclusive, so everything under `out` belongs to this run
    // and the unwind may remove the whole tree on failure.
    let mut cleanup = Cleanup {
        cli: &cli,
        out: &out,
        image_id,
        tag: None,
        keep: false,
    };
    #[cfg(windows)]
    if let Some(wsl) = &wsl_build {
        sky::container_engine::wsl::check_directory(&wsl.distro, &wsl.context, true)?;
    }
    let src = out.join("source");
    util::ensure_dir(&src, 0o700)?;
    for (name, snap) in files {
        let path = src.join(name);
        util::ensure_dir(path.parent().ok_or("Invalid source")?, 0o700)?;
        util::write_new(&path, &snap.bytes, 0o644)?;
    }
    if Some(inspected_digest(&inspect(&cli, image)?)?) != image_digest(image_id) {
        return Err("Pinned base image changed".into());
    }
    let reference = if image.starts_with("sha256:") {
        let refname = format!("sky-base:{}", super::unique_id());
        if !cli
            .command()
            .args(["tag", image_id, &refname])
            .status()
            .map_err(|_| "Cannot tag base")?
            .success()
        {
            return Err("Cannot pin local build base".into());
        }
        cleanup.tag = Some(refname.clone());
        refname
    } else {
        image.to_owned()
    };
    let mut dockerfile = format!(
        "FROM {reference}\nUSER root\nCOPY source /opt/sky/dependency-source\nWORKDIR /opt/sky/dependency-source\n"
    );
    if node {
        let lock = if files.contains_key("package-lock.json") {
            "package-lock.json"
        } else {
            "package.json"
        };
        let manifest_dir = out.join("node-manifests");
        util::ensure_dir(&manifest_dir, 0o700)?;
        let mut digests = String::new();
        for (name, snap) in files {
            if name != lock && name != "package.json" && !name.ends_with("/package.json") {
                continue;
            }
            let destination = manifest_dir.join(name);
            util::ensure_dir(
                destination.parent().ok_or("Invalid manifest location")?,
                0o700,
            )?;
            util::write_new(&destination, &snap.bytes, 0o644)?;
            digests.push_str(&format!("{}  {name}\n", snap.sha256));
        }
        let manifest = std::str::from_utf8(&files["package.json"].bytes)
            .map_err(|_| "Invalid package.json")?;
        let workspaces = sky::json::parse(manifest)
            .map_err(|_| "Invalid package.json")?
            .get("workspaces")
            .is_some();
        util::write_new(&out.join("project.sha256"), digests.as_bytes(), 0o600)?;
        dockerfile.push_str(
            "COPY node-manifests /opt/sky/node-deps/project\nWORKDIR /opt/sky/node-deps/project\n",
        );
        if workspaces {
            dockerfile.push_str("RUN touch /opt/sky/node-deps/workspaces\n");
        }
        let install = if lock == "package.json" {
            "npm install --package-lock=true"
        } else {
            "npm ci"
        };
        let peers = if opts.flag("legacy-peer-deps") {
            " --legacy-peer-deps"
        } else {
            ""
        };
        // The build context stays private on the host. The unprivileged check
        // user needs read/search access to the checksum and dependency tree.
        dockerfile.push_str(&format!("RUN umask 022 && {install}{peers} --ignore-scripts --no-audit --no-fund\nCOPY project.sha256 /opt/sky/node-deps/project.sha256\nRUN chmod -R a+rX,go-w /opt/sky/node-deps\nWORKDIR /opt/sky/dependency-source\n"));
    }
    append_runtime_layers(&mut dockerfile, &plan, with_3d_tools);
    dockerfile.push_str("WORKDIR /\n");
    util::write_new(&out.join("Dockerfile"), dockerfile.as_bytes(), 0o600)?;
    let project_files = JsonValue::Object(
        selected
            .baselines()
            .into_iter()
            .map(|(name, sha256)| (name, util::s(sha256)))
            .collect(),
    );
    let inputs = util::obj(vec![
        ("project_files", project_files),
        ("base_id", util::s(image_id)),
        ("allow_unlocked", JsonValue::Bool(unlocked)),
        ("python", JsonValue::Bool(plan.python_file.is_some())),
        ("with_3d_tools", JsonValue::Bool(with_3d_tools)),
    ]);
    util::write_new(
        &out.join("INPUTS.json"),
        sky::json::stringify(&inputs).as_bytes(),
        0o600,
    )?;
    let log_path = out.join("build.log");
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let log = options.open(&log_path).map_err(|e| e.to_string())?;
    let iid_file = out.join("build.iid");
    let mut command = cli.command();
    let mut build_iid = iid_file.as_os_str();
    let mut build_context = out.as_os_str();
    #[cfg(windows)]
    if let Some(wsl) = &wsl_build {
        command = cli.wsl_build_command(&wsl.config)?;
        build_iid = std::ffi::OsStr::new(&wsl.iid);
        build_context = std::ffi::OsStr::new(&wsl.context);
    }
    let status = command
        .args(["build", "--pull=false", "--iidfile"])
        .arg(build_iid)
        .arg(build_context)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .status()
        .map_err(|_| "Cannot execute image build")?;
    if !status.success() {
        // Preserve the log separately so cleanup removes the source snapshot
        // and a retry can reuse --output. Hard-link creation never clobbers a
        // previous diagnostic. On filesystems without links, keep the context.
        let saved = out.with_file_name(format!("sky-build-{}.log", super::unique_id()));
        let saved = if fs::hard_link(&log_path, &saved).is_ok() {
            saved
        } else {
            cleanup.keep = true;
            log_path
        };
        return Err(format!(
            "Build failed ({status}); inspect {}",
            saved.display()
        ));
    }
    if Some(inspected_digest(&inspect(&cli, &reference)?)?) != image_digest(image_id) {
        return Err("Pinned base image changed during build".into());
    }
    let built = util::read_text(&iid_file, 128)?;
    let digest = image_digest(built.trim()).ok_or("Build returned an invalid image ID")?;
    let result = inspect(&cli, &format!("sha256:{digest}"))?;
    if result
        .get("Config")
        .and_then(|config| config.get("Volumes"))
        .and_then(JsonValue::as_object)
        .is_some_and(|volumes| !volumes.is_empty())
    {
        return Err("Result image has implicit mounts".into());
    }
    let result_id = format!("sha256:{}", inspected_digest(&result)?);
    util::write_new(
        &out.join("IMAGE.json"),
        sky::json::stringify(&result).as_bytes(),
        0o600,
    )?;
    let evidence = out.to_str().ok_or("Output path is not valid UTF-8")?;
    fs::remove_file(&iid_file).map_err(|e| e.to_string())?;
    // The operator's existing tag may only change after validation and
    // evidence writes succeed. Publish the exact inspected image.
    if !cli
        .command()
        .args(["tag", &result_id, tag])
        .status()
        .map_err(|_| "Cannot publish prepared image tag")?
        .success()
    {
        return Err("Cannot publish prepared image tag".into());
    }
    // The evidence directory is published from here on; the unwind below only
    // prunes the random base tag once it is no longer needed by anything.
    cleanup.keep = true;
    println!(
        "{}",
        util::obj(vec![
            ("ok", JsonValue::Bool(true)),
            ("image", util::s(result_id)),
            ("base", util::s(image_id)),
            ("network_during_preparation", JsonValue::Bool(true)),
            ("model_calls", util::n(0)),
            ("evidence", util::s(evidence)),
        ])
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_profile_fails_before_output_or_cli() {
        let tmp = util::TempDir::new().unwrap();
        let runtime = tmp.path().join("runtime");
        util::ensure_dir(&runtime, 0o700).unwrap();
        util::write_new(
            &runtime.join("engine.json"),
            br#"{"transport":"wsl"}"#,
            0o600,
        )
        .unwrap();
        let output = tmp.path().join("must-not-exist");
        let mut opts = Opts::default();
        opts.values
            .insert("output".into(), vec![output.to_string_lossy().into_owned()]);
        let error = prepare(tmp.path(), &opts).unwrap_err();
        assert!(error.contains("Invalid OCI kind"));
        assert!(!output.exists());
        std::fs::write(runtime.join("engine.json"), br#"{"transport":"other"}"#).unwrap();
        let other_error = prepare(tmp.path(), &opts).unwrap_err();
        assert!(!other_error.contains("prepare-image is not supported for WSL"));
        assert!(!output.exists());
    }

    #[test]
    fn python_manifest_requires_lock_unless_unlocked() {
        assert!(plan_manifests(|f| f == "requirements.txt", false).is_err());
        let unlocked = plan_manifests(|f| f == "requirements.txt", true).unwrap();
        assert_eq!(unlocked.python_file, Some("requirements.txt"));
        let locked = plan_manifests(|f| f == "requirements.lock", false).unwrap();
        assert_eq!(locked.python_file, Some("requirements.lock"));
    }

    #[test]
    fn hybrid_rust_python_and_3d_tools_layers_are_rendered() {
        let plan = plan_manifests(
            |f| matches!(f, "Cargo.toml" | "Cargo.lock" | "requirements.lock"),
            false,
        )
        .unwrap();
        let mut dockerfile = String::new();
        append_runtime_layers(&mut dockerfile, &plan, true);
        assert!(dockerfile.contains("cargo fetch --locked"));
        assert!(dockerfile.contains("python3 -m venv /opt/sky/python-venv"));
        assert!(dockerfile.contains("-r requirements.lock"));
        assert!(dockerfile.contains("libgl1-mesa-dri"));
        assert!(dockerfile.contains("ENV LIBGL_ALWAYS_SOFTWARE=1"));
    }

    #[test]
    fn rejects_projects_without_supported_manifest() {
        assert_eq!(
            plan_manifests(|_| false, true).unwrap_err(),
            "Missing supported root dependency manifest"
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires WSL Docker and a locally available pinned Python image reference"]
    fn wsl_prepare_image_end_to_end() {
        let distro = std::env::var("SKY_TEST_WSL_DISTRO").unwrap();
        let image = std::env::var("SKY_TEST_WSL_IMAGE_REF").unwrap();
        let temp = util::TempDir::new().unwrap();
        let base = temp.path().join("install");
        super::super::install::install(&base, None).unwrap();
        let mut setup = Opts::default();
        for (key, value) in [
            ("engine", "docker"),
            ("wsl-distro", distro.as_str()),
            ("image", image.as_str()),
            ("provider", "loopback-responses"),
            ("base-url", "http://127.0.0.1:9/v1"),
            ("model", "fixture"),
            ("key-env", "SKY_WSL_TEST_KEY"),
        ] {
            setup.values.insert(key.into(), vec![value.into()]);
        }
        super::super::config::setup(&base, &setup).unwrap();
        let doc = sky::json::parse_control(
            &sky::contract::read_control_file(&base.join("runtime/engine.json")).unwrap(),
        )
        .unwrap();
        let engine = sky::container_engine::Engine::load(&doc).unwrap();
        let mut random = [0u8; 16];
        sky::secutil::fill_random(&mut random).unwrap();
        let nonce = sky::sha256::hex(&random);
        let tag = format!("sky-wsl-preptest:{nonce}");
        let project = temp.path().join("Проект & тест");
        let output = temp.path().join("Результат & тест");
        util::ensure_dir(&project, 0o700).unwrap();
        util::write_new(&project.join("requirements.lock"), b"", 0o600).unwrap();
        util::write_new(&project.join("fixture.py"), nonce.as_bytes(), 0o600).unwrap();
        let mut opts = Opts::default();
        for (key, value) in [
            ("project", project.to_str().unwrap()),
            ("output", output.to_str().unwrap()),
            ("tag", tag.as_str()),
        ] {
            opts.values.insert(key.into(), vec![value.into()]);
        }
        let prepared = prepare(&base, &opts);
        // Only delete our random tag when it resolves to the exact image
        // recorded in this test's own evidence directory.
        let evidence = std::fs::read_to_string(output.join("IMAGE.json"))
            .ok()
            .and_then(|s| sky::json::parse_control(&s).ok());
        if let Some(expected) = evidence
            .as_ref()
            .and_then(|v| v.get("Id"))
            .and_then(JsonValue::as_str)
        {
            if let Ok(observed) = inspect(&engine, &tag) {
                if observed.get("Id").and_then(JsonValue::as_str) == Some(expected) {
                    assert!(
                        engine
                            .command()
                            .args(["image", "rm", &tag])
                            .output()
                            .unwrap()
                            .status
                            .success()
                    );
                }
            }
        }
        assert_eq!(prepared.unwrap(), 0);
        assert!(evidence.is_some());
        assert!(!output.join("build.iid").exists());
        assert!(
            inspect(&engine, &tag).is_err(),
            "test image tag was not cleaned up"
        );
        assert!(!std::fs::read_dir(&base).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("sky-tmp-")
        }));

        let bad_project = temp.path().join("Ошибка проект");
        let bad_output = temp.path().join("Ошибка результат");
        util::ensure_dir(&bad_project, 0o700).unwrap();
        util::write_new(
            &bad_project.join("requirements.lock"),
            b"@@invalid requirement@@\n",
            0o600,
        )
        .unwrap();
        let bad_tag = format!("sky-wsl-preptest-error:{nonce}");
        let mut bad = Opts::default();
        for (key, value) in [
            ("project", bad_project.to_str().unwrap()),
            ("output", bad_output.to_str().unwrap()),
            ("tag", bad_tag.as_str()),
        ] {
            bad.values.insert(key.into(), vec![value.into()]);
        }
        assert!(prepare(&base, &bad).unwrap_err().contains("Build failed"));
        assert!(inspect(&engine, &bad_tag).is_err());
        assert!(!std::fs::read_dir(&base).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("sky-tmp-")
        }));
    }
}
