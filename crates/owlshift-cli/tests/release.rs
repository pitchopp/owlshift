//! The release (OWL-540): the guards of `release.yml`, which only a tag
//! runs; the tag's check; the Homebrew formula; the Linux install script;
//! and (OWL-549) the guards of `formula.yml`, which only a published release
//! runs, with the scripts that verify the release and commit its formula.
//! The scripts are run with `sh`, as the workflows and a user run them.

use std::fs;
use std::path::{Path, PathBuf};

/// The testkit's, which this crate cannot depend on: the testkit depends on
/// it.
#[cfg(unix)]
#[allow(dead_code, reason = "these tests use part of it")]
#[path = "../../owlshift-testkit/src/stand_in.rs"]
mod stand_in;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    fs::read_to_string(root().join(path)).unwrap()
}

/// The jobs of a workflow, by name: the lines of each, from its `  name:`
/// line under `jobs:` to the next one.
fn jobs(workflow: &str) -> Vec<(String, String)> {
    let mut jobs: Vec<(String, String)> = Vec::new();
    let mut in_jobs = false;
    for line in workflow.lines() {
        if line == "jobs:" {
            in_jobs = true;
        } else if in_jobs
            && line.starts_with("  ")
            && !line.starts_with("   ")
            && line.ends_with(':')
        {
            jobs.push((line.trim().trim_end_matches(':').to_owned(), String::new()));
        } else if let Some((_, body)) = jobs.last_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    jobs
}

/// A tag is the only thing that runs `release.yml`, so its guards are pinned
/// here: a release is a draft of a checked tag, signed then checked against
/// the repository's public key, and built without a cache. The signing key
/// is in one job, of the environment `release`, which runs no action; the
/// token that writes is in another job, which has no secret.
#[test]
fn the_release_workflow_keeps_its_guards() {
    let workflow = read(".github/workflows/release.yml");
    let lines: Vec<&str> = workflow.lines().map(str::trim).collect();
    for guard in [
        "tags: ['v*']",
        "version=$(sh scripts/release/version.sh \"$TAG\")",
        "if ! git merge-base --is-ancestor \"$GITHUB_SHA\" origin/main; then",
        "sh scripts/release/homebrew-formula.sh \"$VERSION\" dist/SHA256SUMS > formula/owlshift.rb",
        "run: minisign -V -p ../minisign.pub -m SHA256SUMS",
        "gh release create \"$TAG\" -R \"$GITHUB_REPOSITORY\" --draft --verify-tag \\",
    ] {
        assert!(lines.contains(&guard), "release.yml lost `{guard}`");
    }
    assert!(
        !workflow.contains("actions/cache") && !workflow.contains("rust-cache"),
        "a release is built without a cache"
    );
    let jobs = jobs(&workflow);
    let holding = |text: &str| -> Vec<&str> {
        jobs.iter()
            .filter(|(_, body)| body.contains(text))
            .map(|(name, _)| name.as_str())
            .collect()
    };
    assert_eq!(holding("environment: release"), ["sign"]);
    assert_eq!(holding("secrets."), ["sign"]);
    assert_eq!(holding("contents: write"), ["publish"]);
    let job = |name: &str| &jobs.iter().find(|(job, _)| job == name).unwrap().1;
    assert!(
        job("build").contains("needs: [version, notices]"),
        "no archive is built before the notices"
    );
    let sign = job("sign");
    assert!(
        !sign.contains("uses:"),
        "the job holding the key runs no action"
    );
    // OWL-548: every archive carries its target's notices, written before
    // any build.
    for guard in [
        "sh scripts/release/notices.sh notices",
        "test -s \"notices/$TARGET/THIRD-PARTY-NOTICES.txt\"",
        "cp \"target/$TARGET/release/owlshift\" LICENSE README.md \"notices/$TARGET/THIRD-PARTY-NOTICES.txt\" \"dist/$name/\"",
    ] {
        assert!(lines.contains(&guard), "release.yml lost `{guard}`");
    }
    // The key the release is checked against: minisign's two lines.
    let key = read("minisign.pub");
    let key: Vec<&str> = key.lines().collect();
    assert!(
        key.len() == 2
            && key[0].starts_with("untrusted comment: minisign public key ")
            && key[1].starts_with("RW"),
        "{key:?}"
    );
}

/// `owlshift self-update` (OWL-541) asks for the archives the release
/// workflow builds, by the name `install.sh` asks for.
#[test]
fn self_update_names_the_archives_of_the_release() {
    let update = read("crates/owlshift-cli/src/self_update_cmd.rs");
    assert!(update.contains("format!(\"owlshift-{version}-{target}\")"));
    assert!(read("install.sh").contains("name=owlshift-$version-$target"));
    let workflow = read(".github/workflows/release.yml");
    let targets: Vec<&str> = workflow
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- target: "))
        .collect();
    assert_eq!(targets.len(), 4, "{targets:?}");
    for target in targets {
        assert!(update.contains(&format!("Some(\"{target}\")")), "{target}");
    }
}

#[cfg(unix)]
fn sh(script: &Path, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
    std::process::Command::new("sh")
        .arg(script)
        .args(args)
        .envs(envs.iter().copied())
        .output()
        .unwrap()
}

#[cfg(unix)]
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The release workflow's first job: a tag `v<version>` passes only when
/// `<version>` is the workspace's and CHANGELOG.md has its section. Run on
/// the repository itself, so a version bump without its changelog section
/// fails here rather than at the tag.
#[cfg(unix)]
#[test]
fn a_tag_must_name_the_workspace_version_and_its_changelog_section() {
    let script = root().join("scripts/release/version.sh");
    let repository = root();
    let repository = repository.to_str().unwrap();
    let version = env!("CARGO_PKG_VERSION");

    let tagged = sh(&script, &[&format!("v{version}"), repository], &[]);
    assert!(tagged.status.success(), "{}", text(&tagged.stderr));
    assert_eq!(text(&tagged.stdout), format!("{version}\n"));

    let other = sh(&script, &["v99.0.0", repository], &[]);
    assert!(!other.status.success());
    assert!(
        text(&other.stderr).contains(&format!("is not v{version}")),
        "{}",
        text(&other.stderr)
    );

    // A heading that only starts like the version is not its section.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"1.2.3\"\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("CHANGELOG.md"),
        "# Changelog\n\n## 1.2.30\n",
    )
    .unwrap();
    let unlisted = sh(&script, &["v1.2.3", dir.path().to_str().unwrap()], &[]);
    assert!(!unlisted.status.success());
    assert!(
        text(&unlisted.stderr).contains("no '## 1.2.3' section"),
        "{}",
        text(&unlisted.stderr)
    );
}

/// The formula names each macOS archive with the checksum SHA256SUMS lists,
/// and is not rendered when one is missing.
#[cfg(unix)]
#[test]
fn the_formula_names_each_macos_archive_and_its_checksum() {
    let script = root().join("scripts/release/homebrew-formula.sh");
    let dir = tempfile::tempdir().unwrap();
    let sums = dir.path().join("SHA256SUMS");
    let line = |digit: char, target: &str| {
        format!(
            "{}  owlshift-0.1.0-{target}.tar.gz\n",
            digit.to_string().repeat(64)
        )
    };
    let all = [
        line('a', "aarch64-apple-darwin"),
        line('b', "aarch64-unknown-linux-musl"),
        line('c', "x86_64-apple-darwin"),
        line('d', "x86_64-unknown-linux-musl"),
    ];
    fs::write(&sums, all.concat()).unwrap();
    let rendered = sh(&script, &["0.1.0", sums.to_str().unwrap()], &[]);
    assert!(rendered.status.success(), "{}", text(&rendered.stderr));
    let formula = text(&rendered.stdout);
    let base = "https://github.com/pitchopp/owlshift/releases/download/v0.1.0";
    for (target, digit) in [("aarch64-apple-darwin", 'a'), ("x86_64-apple-darwin", 'c')] {
        let pair = format!(
            "url \"{base}/owlshift-0.1.0-{target}.tar.gz\"\n      sha256 \"{}\"",
            digit.to_string().repeat(64)
        );
        assert!(formula.contains(&pair), "{formula}");
    }
    assert!(formula.contains("  version \"0.1.0\"\n"), "{formula}");

    fs::write(
        &sums,
        [&all[0], &all[1], &all[3]].map(String::as_str).concat(),
    )
    .unwrap();
    let missing = sh(&script, &["0.1.0", sums.to_str().unwrap()], &[]);
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());
    assert!(
        text(&missing.stderr).contains("does not list owlshift-0.1.0-x86_64-apple-darwin.tar.gz"),
        "{}",
        text(&missing.stderr)
    );
}

/// The install script, on a copy of a release served from files: it
/// installs the archive whose checksum SHA256SUMS lists, leaving nothing
/// else in the folder; it refuses a version that is not one, an archive
/// SHA256SUMS does not list and an archive whose checksum differs, and then
/// installs nothing.
#[cfg(target_os = "linux")]
#[test]
fn the_install_script_installs_only_an_archive_whose_checksum_matches() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let target = match std::env::consts::ARCH {
        "x86_64" => "x86_64-unknown-linux-musl",
        "aarch64" => "aarch64-unknown-linux-musl",
        _ => return,
    };
    let script = root().join("install.sh");
    let dir = tempfile::tempdir().unwrap();
    let name = format!("owlshift-0.1.0-{target}");
    let archive = format!("{name}.tar.gz");
    let binary = "#!/bin/sh\necho owlshift 0.1.0\n";
    fs::create_dir_all(dir.path().join("stage").join(&name)).unwrap();
    fs::write(
        dir.path().join("stage").join(&name).join("owlshift"),
        binary,
    )
    .unwrap();
    // A release, and a copy whose SHA256SUMS lists another archive.
    let release = |folder: &str| {
        let at = dir.path().join(folder).join("v0.1.0");
        fs::create_dir_all(&at).unwrap();
        let packed = Command::new("tar")
            .arg("-czf")
            .arg(at.join(&archive))
            .arg("-C")
            .arg(dir.path().join("stage"))
            .arg(&name)
            .status()
            .unwrap();
        assert!(packed.success());
        let sums = Command::new("sha256sum")
            .arg(&archive)
            .current_dir(&at)
            .output()
            .unwrap();
        assert!(sums.status.success());
        fs::write(at.join("SHA256SUMS"), &sums.stdout).unwrap();
        at
    };
    release("good");
    let unlisted = release("unlisted");
    let sums = fs::read_to_string(unlisted.join("SHA256SUMS")).unwrap();
    fs::write(
        unlisted.join("SHA256SUMS"),
        sums.replace(&archive, &format!("other-{archive}")),
    )
    .unwrap();
    let tampered = release("tampered");
    let mut bytes = fs::read(tampered.join(&archive)).unwrap();
    bytes.push(0);
    fs::write(tampered.join(&archive), bytes).unwrap();

    let install = |folder: &str, version: &str, into: &Path| {
        let releases = format!("file://{}", dir.path().join(folder).display());
        sh(
            &script,
            &[],
            &[
                ("OWLSHIFT_RELEASES_URL", releases.as_str()),
                ("OWLSHIFT_VERSION", version),
                ("OWLSHIFT_INSTALL_DIR", into.to_str().unwrap()),
            ],
        )
    };

    let bin = dir.path().join("bin");
    let installed = install("good", "v0.1.0", &bin);
    assert!(installed.status.success(), "{}", text(&installed.stderr));
    assert_eq!(fs::read_to_string(bin.join("owlshift")).unwrap(), binary);
    let mode = fs::metadata(bin.join("owlshift"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
    let left: Vec<_> = fs::read_dir(&bin)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["owlshift"]);

    let unlisted_refusal = format!("SHA256SUMS does not list {archive}");
    let tampered_refusal = format!("the checksum of {archive} is");
    for (folder, version, refusal) in [
        ("good", "0.1.0/../../x", "is not a release version"),
        ("unlisted", "0.1.0", unlisted_refusal.as_str()),
        ("tampered", "0.1.0", tampered_refusal.as_str()),
    ] {
        let into = dir.path().join(format!("bin-{folder}"));
        let refused = install(folder, version, &into);
        assert!(!refused.status.success(), "{folder}");
        assert!(
            text(&refused.stderr).contains(refusal),
            "{folder}: {}",
            text(&refused.stderr)
        );
        assert!(!into.exists(), "{folder}: nothing is installed");
    }
}

/// The targets whose notices `notices.sh` writes by default are the targets
/// the release builds, so no archive lacks its notices.
#[test]
fn the_notices_cover_every_target_the_release_builds() {
    let workflow = read(".github/workflows/release.yml");
    let mut built: Vec<&str> = workflow
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- target: "))
        .collect();
    let script = read("scripts/release/notices.sh");
    let listed = script
        .lines()
        .find_map(|line| line.strip_prefix("TARGETS=\""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("notices.sh lists its targets");
    let mut listed: Vec<&str> = listed.split(' ').collect();
    built.sort_unstable();
    listed.sort_unstable();
    assert_eq!(built.len(), 4, "{built:?}");
    assert_eq!(built, listed);
    // CI writes them too, so a refused licence fails its pull request.
    assert!(
        read(".github/workflows/ci.yml")
            .lines()
            .any(|line| line.trim() == "sh scripts/release/notices.sh \"$RUNNER_TEMP/notices\""),
        "ci.yml no longer checks the licences"
    );
}

/// `notices.sh` with a stand-in `cargo`: it asks cargo-about for one
/// target's notices, offline and failing on a refused licence, appends the
/// fonts' licences, and writes no file when cargo-about fails.
#[cfg(unix)]
#[test]
fn the_notices_hold_the_crates_and_the_fonts_or_nothing() {
    let script = root().join("scripts/release/notices.sh");
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    // Records its arguments, then writes the file `-o` names, or fails when
    // FAKE_FAIL is set.
    let cargo = bin.join("cargo");
    stand_in::write_executable(
        &cargo,
        "#!/bin/sh\n\
         printf '%s\\n' \"$@\" > \"$FAKE_ARGS\"\n\
         [ -z \"${FAKE_FAIL:-}\" ] || exit 1\n\
         while [ \"$#\" -gt 0 ]; do\n\
         \x20   if [ \"$1\" = -o ]; then echo 'crate notices' > \"$2\"; fi\n\
         \x20   shift\n\
         done\n",
    );
    // OWL-551: answers `--print sysroot` with FAKE_SYSROOT, `--version`, and
    // fails when FAKE_RUSTC_FAIL is set.
    let rustc = bin.join("rustc");
    stand_in::write_executable(
        &rustc,
        "#!/bin/sh\n\
         [ -z \"${FAKE_RUSTC_FAIL:-}\" ] || exit 1\n\
         case \"$1\" in\n\
         --version) echo 'rustc 9.9.9 (stand-in)' ;;\n\
         --print) echo \"$FAKE_SYSROOT\" ;;\n\
         esac\n",
    );
    let sysroot = dir.path().join("sysroot");
    let doc = sysroot.join("share/doc/rust");
    fs::create_dir_all(&doc).unwrap();
    let html = doc.join("COPYRIGHT-library.html");
    let pre = "Copyright (c) A <a@example.org>\n    indented line\nlast line";
    fs::write(
        &html,
        "<html><head><title>T</title><style>p{}</style></head><body>\
         <h1>Std notices</h1><script>var secret = 1;</script>\
         <p>Fish &amp; chips</p>\
         <pre>Copyright (c) A &lt;a@example.org&gt;\n    indented line\nlast line</pre>\
         </body></html>",
    )
    .unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let args = dir.path().join("args");
    let out = dir.path().join("out");
    let targets = [
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
    ];
    let run_with = |fail: &str, rustc_fail: &str, targets: &[&str]| {
        let mut argv = vec![out.to_str().unwrap()];
        argv.extend_from_slice(targets);
        sh(
            &script,
            &argv,
            &[
                ("PATH", path.as_str()),
                ("FAKE_ARGS", args.to_str().unwrap()),
                ("FAKE_FAIL", fail),
                ("FAKE_RUSTC_FAIL", rustc_fail),
                ("FAKE_SYSROOT", sysroot.to_str().unwrap()),
            ],
        )
    };
    let run = |fail: &str| run_with(fail, "", &["x86_64-unknown-linux-musl"]);
    let file = out.join("x86_64-unknown-linux-musl/THIRD-PARTY-NOTICES.txt");

    // Every target's file holds the std section after the fonts, as text;
    // only the Linux files hold musl's.
    let all = run_with("", "", &targets);
    assert!(all.status.success(), "{}", text(&all.stderr));
    let musl = fs::read_to_string(root().join("scripts/release/musl-COPYRIGHT")).unwrap();
    let fonts_dir = root().join("crates/owlshift-runner/src/ui/assets/fonts");
    let last_font = fs::read_to_string(fonts_dir.join("OFL-JetBrainsMono.txt")).unwrap();
    let rule = "=".repeat(80);
    for target in targets {
        let notices = fs::read_to_string(out.join(target).join("THIRD-PARTY-NOTICES.txt")).unwrap();
        let header = format!(
            "{rule}\nThe Rust standard library (COPYRIGHT-library.html of rustc 9.9.9 (stand-in))\n\n"
        );
        let at = notices
            .find(&header)
            .unwrap_or_else(|| panic!("{target}: no std section"));
        assert!(
            at > notices.find(&last_font).unwrap(),
            "{target}: std follows the fonts"
        );
        let section = &notices[at + header.len()..];
        let std = section.split(&rule).next().unwrap();
        assert!(std.contains("Std notices"), "{target}: {std}");
        assert!(std.contains("Fish & chips"), "{target}: {std}");
        assert!(std.contains(pre), "{target}: <pre> is kept as it is: {std}");
        assert!(!std.contains("secret") && !std.contains("<h1>") && !std.contains("&amp;"));
        let linux = target.ends_with("-linux-musl");
        assert_eq!(
            notices.contains(&format!(
                "{rule}\nmusl libc (scripts/release/musl-COPYRIGHT)\n\n{musl}"
            )),
            linux,
            "{target}: musl only on Linux"
        );
    }

    let written = run("");
    assert!(written.status.success(), "{}", text(&written.stderr));
    let recorded = fs::read_to_string(&args).unwrap();
    let recorded: Vec<&str> = recorded.lines().collect();
    for wanted in ["about", "generate", "--frozen", "--fail"] {
        assert!(recorded.contains(&wanted), "{recorded:?}");
    }
    assert!(
        recorded
            .windows(2)
            .any(|pair| pair == ["--target", "x86_64-unknown-linux-musl"]),
        "{recorded:?}"
    );
    let notices = fs::read_to_string(&file).unwrap();
    assert!(notices.starts_with("crate notices\n"), "{notices}");
    let fonts = root().join("crates/owlshift-runner/src/ui/assets/fonts");
    for licence in ["OFL-BricolageGrotesque.txt", "OFL-JetBrainsMono.txt"] {
        assert!(
            notices.contains(&format!("SIL Open Font License 1.1 ({licence})")),
            "{licence}"
        );
        assert!(notices.contains(&fs::read_to_string(fonts.join(licence)).unwrap()));
    }

    let refused = run("1");
    assert!(!refused.status.success());
    assert!(
        text(&refused.stderr)
            .contains("the notices of x86_64-unknown-linux-musl could not be written"),
        "{}",
        text(&refused.stderr)
    );
    assert!(!file.exists(), "no notices are left behind");
    let left = || {
        fs::read_dir(out.join("x86_64-unknown-linux-musl"))
            .unwrap()
            .count()
    };
    assert_eq!(left(), 0);

    // A std notice that is missing, converts to nothing, or cannot be
    // located leaves no file either.
    let saved = fs::read_to_string(&html).unwrap();
    let written_before = || {
        let ok = run("");
        assert!(ok.status.success(), "{}", text(&ok.stderr));
        assert!(file.exists(), "a file from an earlier run exists");
    };
    written_before();
    fs::write(&html, "<html><script>x</script> \n</html>").unwrap();
    let empty = run("");
    assert!(!empty.status.success());
    assert!(
        text(&empty.stderr).contains("standard library notice"),
        "{}",
        text(&empty.stderr)
    );
    assert!(!file.exists());
    assert_eq!(left(), 0);
    fs::write(&html, &saved).unwrap();
    written_before();
    fs::remove_file(&html).unwrap();
    let missing = run("");
    assert!(!missing.status.success());
    assert!(!file.exists());
    assert_eq!(left(), 0);
    fs::write(&html, saved).unwrap();
    written_before();
    let no_rustc = run_with("", "1", &["x86_64-unknown-linux-musl"]);
    assert!(!no_rustc.status.success());
    assert!(!file.exists());
    assert_eq!(left(), 0);
}

/// The vendored musl notice is the licence text, with its version first.
#[test]
fn the_vendored_musl_notice_names_its_version_and_holds_the_licence() {
    let musl = read("scripts/release/musl-COPYRIGHT");
    assert!(musl.starts_with("musl "), "{musl}");
    assert!(musl.contains("standard MIT license"));
}

/// `formula.yml` (OWL-549), which only a published release runs: it commits
/// the formula on main with no review, so its guards are pinned here. Every
/// job's token is read-only. The release is verified in a job with no
/// secret; the job that writes is the only one of the environment `formula`
/// and the only one holding its deploy key (OWL-21), and runs the commit
/// script, which never force-pushes.
#[test]
fn the_formula_workflow_keeps_its_guards() {
    // A Windows checkout may have CRLF line endings.
    let workflow = read(".github/workflows/formula.yml").replace("\r\n", "\n");
    let lines: Vec<&str> = workflow.lines().map(str::trim).collect();
    for guard in [
        "types: [published]",
        "if: ${{ !github.event.release.prerelease }}",
        "status=$(gh api \"repos/$GITHUB_REPOSITORY/compare/main...$GITHUB_SHA\" --jq .status)",
        "sh scripts/release/formula-verify.sh \"$VERSION\" \"$RUNNER_TEMP/release\"",
        "needs: formula",
        "printf '%s\\n' \"$FORMULA\" > \"$RUNNER_TEMP/owlshift.rb\"",
        "sh scripts/release/formula-commit.sh \"$VERSION\" \"$RUNNER_TEMP/owlshift.rb\" \"git@github.com:$GITHUB_REPOSITORY.git\"",
        "FORMULA_DEPLOY_KEY: ${{ secrets.FORMULA_DEPLOY_KEY }}",
        "printf '%s\\n' \"$FORMULA_DEPLOY_KEY\" | ssh-add -",
        "unset FORMULA_DEPLOY_KEY",
        "export GIT_SSH_COMMAND=\"ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout=30 -o StrictHostKeyChecking=yes -o UserKnownHostsFile=$RUNNER_TEMP/known_hosts\"",
    ] {
        assert!(lines.contains(&guard), "formula.yml lost `{guard}`");
    }
    let top = workflow.split("\njobs:").next().unwrap();
    assert!(top.contains("\npermissions:\n  contents: read\n"), "{top}");
    let jobs = jobs(&workflow);
    let holding = |text: &str| -> Vec<&str> {
        jobs.iter()
            .filter(|(_, body)| body.contains(text))
            .map(|(name, _)| name.as_str())
            .collect()
    };
    assert!(holding("contents: write").is_empty());
    assert_eq!(holding("formula-verify.sh"), ["formula"]);
    assert_eq!(holding("formula-commit.sh"), ["commit"]);
    assert_eq!(holding("environment: formula"), ["commit"]);
    assert_eq!(holding("secrets."), ["commit"]);
    assert_eq!(
        workflow.matches("secrets.").count(),
        workflow.matches("secrets.FORMULA_DEPLOY_KEY").count()
    );
    let code = |text: &str| -> Vec<String> {
        text.lines()
            .map(str::trim)
            .filter(|line| !line.starts_with('#'))
            .map(str::to_owned)
            .collect()
    };
    for banned in ["git push", "--force", "pull_request"] {
        assert!(
            !code(&workflow).iter().any(|line| line.contains(banned)),
            "formula.yml uses `{banned}`"
        );
    }
    // The script runs git alone: the key and the host keys are the
    // workflow's, and its one push names a single ref with no `+`.
    let commit = code(&read("scripts/release/formula-commit.sh").replace("\r\n", "\n"));
    for banned in ["--force", "gh ", "ssh", "--mirror", "--all"] {
        assert!(
            !commit.iter().any(|line| line.contains(banned)),
            "formula-commit.sh uses `{banned}`"
        );
    }
    let pushes: Vec<&String> = commit
        .iter()
        .filter(|line| line.contains(" push "))
        .collect();
    assert_eq!(pushes.len(), 1, "{pushes:?}");
    assert!(
        pushes[0].ends_with("\"$commit:refs/heads/main\" > \"$work/output\" 2>&1; then"),
        "{}",
        pushes[0]
    );
}

/// Writes an executable stand-in for a command into `bin`.
#[cfg(unix)]
fn stand_in(bin: &Path, name: &str, body: &str) {
    stand_in::write_executable(&bin.join(name), format!("#!/bin/sh\n{body}"));
}

/// `formula-verify.sh` on a copy of a release served from files, with a
/// stand-in `minisign`: it renders the formula only when the signature
/// verifies, its trusted comment names the version, and each macOS archive
/// has the checksum SHA256SUMS lists; otherwise it leaves no formula.
#[cfg(unix)]
#[test]
fn the_formula_is_rendered_only_from_a_release_that_verifies() {
    use sha2::{Digest, Sha256};

    let script = root().join("scripts/release/formula-verify.sh");
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    // Records its arguments, prints the trusted comment FAKE_COMMENT, or
    // fails when FAKE_FAIL is set.
    stand_in(
        &bin,
        "minisign",
        "printf '%s\\n' \"$@\" > \"$FAKE_ARGS\"\n\
         [ -z \"${FAKE_FAIL:-}\" ] || exit 1\n\
         printf '%s\\n' \"$FAKE_COMMENT\"\n",
    );
    let release = dir.path().join("releases/v0.1.0");
    fs::create_dir_all(&release).unwrap();
    let mut sums = String::new();
    for target in [
        "aarch64-apple-darwin",
        "aarch64-unknown-linux-musl",
        "x86_64-apple-darwin",
        "x86_64-unknown-linux-musl",
    ] {
        let archive = format!("owlshift-0.1.0-{target}.tar.gz");
        let bytes = format!("archive of {target}");
        fs::write(release.join(&archive), &bytes).unwrap();
        let digest: String = Sha256::digest(bytes.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        sums.push_str(&format!("{digest}  {archive}\n"));
    }
    fs::write(release.join("SHA256SUMS"), &sums).unwrap();
    fs::write(release.join("SHA256SUMS.minisig"), "signature\n").unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let releases = format!("file://{}", dir.path().join("releases").display());
    let args = dir.path().join("args");
    let out = dir.path().join("out");
    let run = |version: &str, comment: &str, fail: &str| {
        sh(
            &script,
            &[version, out.to_str().unwrap()],
            &[
                ("PATH", path.as_str()),
                ("OWLSHIFT_RELEASES_URL", releases.as_str()),
                ("FAKE_ARGS", args.to_str().unwrap()),
                ("FAKE_COMMENT", comment),
                ("FAKE_FAIL", fail),
            ],
        )
    };
    let formula = out.join("owlshift.rb");

    let verified = run("0.1.0", "owlshift 0.1.0", "");
    assert!(verified.status.success(), "{}", text(&verified.stderr));
    let recorded = fs::read_to_string(&args).unwrap();
    let recorded: Vec<&str> = recorded.lines().collect();
    assert_eq!(recorded[..3], ["-V", "-Q", "-p"], "{recorded:?}");
    assert!(recorded[3].ends_with("/minisign.pub"), "{recorded:?}");
    assert_eq!(
        recorded[4..],
        ["-m", out.join("SHA256SUMS").to_str().unwrap()]
    );
    let rendered = fs::read_to_string(&formula).unwrap();
    assert!(rendered.contains("  version \"0.1.0\"\n"), "{rendered}");
    assert!(rendered.contains(&sums[..64]), "{rendered}");

    let mut refusals = vec![
        (run("0.1", "owlshift 0.1", ""), "'0.1' is not a version"),
        (
            run("0.1.0", "owlshift 0.1.0", "1"),
            "does not verify with minisign.pub",
        ),
        (
            run("0.1.0", "owlshift 0.0.9", ""),
            "signed as 'owlshift 0.0.9', not 'owlshift 0.1.0'",
        ),
    ];
    fs::write(
        release.join("owlshift-0.1.0-x86_64-apple-darwin.tar.gz"),
        "another archive",
    )
    .unwrap();
    refusals.push((
        run("0.1.0", "owlshift 0.1.0", ""),
        "owlshift-0.1.0-x86_64-apple-darwin.tar.gz has the checksum",
    ));
    for (refused, reason) in refusals {
        assert!(!refused.status.success());
        assert!(
            text(&refused.stderr).contains(reason),
            "{}",
            text(&refused.stderr)
        );
        assert!(!formula.exists(), "no formula is left behind: {reason}");
    }
}

/// `formula-commit.sh` against a bare repository standing for GitHub (OWL-21):
/// one commit on main that changes `Formula/owlshift.rb` alone, by the
/// Actions bot and signed off by it, pushed with no force; nothing when main
/// already has this formula or a newer one; one more try when main moved
/// before the push, and none for a refusal of the remote's.
#[cfg(unix)]
#[test]
fn the_formula_is_committed_on_main_once_and_never_backwards() {
    let script = root().join("scripts/release/formula-commit.sh");
    let dir = tempfile::tempdir().unwrap();
    let real_git = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real_git = text(&real_git.stdout).trim().to_owned();
    let remote = dir.path().join("remote.git");
    let home = dir.path().to_str().unwrap();
    // No configuration of the machine's: no hooks path, signing or branch.
    let isolated = [
        ("HOME", home),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_AUTHOR_NAME", "Someone"),
        ("GIT_AUTHOR_EMAIL", "someone@example.com"),
        ("GIT_COMMITTER_NAME", "Someone"),
        ("GIT_COMMITTER_EMAIL", "someone@example.com"),
    ];
    let git = |args: &[&str], input: Option<&str>| -> String {
        use std::io::Write as _;
        use std::process::Stdio;

        let mut child = std::process::Command::new(&real_git)
            .arg("-C")
            .arg(&remote)
            .args(args)
            .envs(isolated.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.unwrap_or("").as_bytes()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
        text(&output.stdout).trim().to_owned()
    };
    let read = |args: &[&str]| git(args, None);
    fs::create_dir(&remote).unwrap();
    read(&["init", "-q", "--bare", "-b", "main"]);
    // A main of two commits, so that the script's shallow fetch has a
    // boundary.
    let mut head = String::new();
    for readme in ["one", "two"] {
        let blob = git(&["hash-object", "-w", "--stdin"], Some(readme));
        let tree = git(
            &["mktree"],
            Some(&format!("100644 blob {blob}\tREADME.md\n")),
        );
        let mut args = vec!["commit-tree", tree.as_str(), "-m", readme];
        if !head.is_empty() {
            args.extend(["-p", head.as_str()]);
        }
        head = read(&args);
    }
    read(&["update-ref", "refs/heads/main", &head]);

    // Counts the pushes in $FAKE/pushes and, while there are no more than
    // $FAKE_MOVES, moves main on the remote before each.
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    stand_in::write(
        &bin.join("git"),
        &format!(
            "#!/bin/sh\n\
             case \" $* \" in *' push '*)\n\
             \x20   n=$(($(cat \"$FAKE/pushes\" 2>/dev/null || echo 0) + 1))\n\
             \x20   echo \"$n\" > \"$FAKE/pushes\"\n\
             \x20   if [ \"$n\" -le \"${{FAKE_MOVES:-0}}\" ]; then\n\
             \x20       moved=$('{real_git}' -C \"$FAKE_REMOTE\" commit-tree 'main^{{tree}}' -p main -m \"moved $n\")\n\
             \x20       '{real_git}' -C \"$FAKE_REMOTE\" update-ref refs/heads/main \"$moved\"\n\
             \x20   fi ;;\n\
             esac\n\
             exec '{real_git}' \"$@\"\n"
        ),
        &["--version"],
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let formula_of =
        |version: &str| format!("class Owlshift < Formula\n  version \"{version}\"\nend\n");
    let formula = dir.path().join("owlshift.rb");
    let fake = dir.path().join("fake");
    let run = |version: &str, moves: &str| {
        let _ = fs::remove_dir_all(&fake);
        fs::create_dir(&fake).unwrap();
        fs::write(&formula, formula_of(version)).unwrap();
        let mut envs = isolated.to_vec();
        envs.extend([
            ("PATH", path.as_str()),
            ("FAKE", fake.to_str().unwrap()),
            ("FAKE_REMOTE", remote.to_str().unwrap()),
            ("FAKE_MOVES", moves),
        ]);
        let output = sh(
            &script,
            &[version, formula.to_str().unwrap(), remote.to_str().unwrap()],
            &envs,
        );
        let pushes = fs::read_to_string(fake.join("pushes"))
            .map_or(0, |n| n.trim().parse::<usize>().unwrap());
        (output, pushes)
    };
    let bot = "github-actions[bot] <41898282+github-actions[bot]@users.noreply.github.com>";

    // No formula on main yet: one commit on top of main, of the formula alone.
    let (output, pushes) = run("0.2.0", "0");
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(pushes, 1);
    assert_eq!(read(&["rev-parse", "main~1"]), head);
    assert_eq!(
        read(&["diff", "--name-only", "main~1", "main"]),
        "Formula/owlshift.rb"
    );
    assert_eq!(
        read(&["log", "-1", "--format=%an <%ae>|%cn <%ce>"]),
        format!("{bot}|{bot}")
    );
    let message = read(&["log", "-1", "--format=%B"]);
    assert!(
        message.starts_with("Update the Homebrew formula to 0.2.0\n")
            && message.ends_with(&format!("\nSigned-off-by: {bot}")),
        "{message}"
    );
    assert_eq!(
        read(&["show", "main:Formula/owlshift.rb"]) + "\n",
        formula_of("0.2.0")
    );

    // The same formula, or an older one than main's: nothing pushed.
    let committed = read(&["rev-parse", "main"]);
    for version in ["0.2.0", "0.1.9"] {
        let (output, pushes) = run(version, "0");
        assert!(output.status.success(), "{}", text(&output.stderr));
        assert_eq!(pushes, 0, "{version}");
        assert!(text(&output.stdout).starts_with("::notice::"), "{version}");
        assert_eq!(read(&["rev-parse", "main"]), committed);
    }

    // Main moved before the push: fetched again and pushed on top of it.
    let (output, pushes) = run("0.10.0", "1");
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(pushes, 2);
    assert_eq!(read(&["log", "-1", "--format=%s", "main~1"]), "moved 1");
    assert_eq!(read(&["rev-parse", "main~2"]), committed);
    assert_eq!(
        read(&["show", "main:Formula/owlshift.rb"]) + "\n",
        formula_of("0.10.0")
    );

    // Moved twice, or refused by the remote: it fails, saying why.
    let moved = read(&["rev-parse", "main"]);
    let (output, pushes) = run("0.11.0", "2");
    assert!(!output.status.success());
    assert_eq!(pushes, 2);
    assert!(
        text(&output.stderr).contains("main moved twice"),
        "{}",
        text(&output.stderr)
    );
    assert_eq!(read(&["rev-parse", "main~2"]), moved);
    stand_in::write_executable(
        &remote.join("hooks/pre-receive"),
        "#!/bin/sh\necho 'refused by a rule' >&2\nexit 1\n",
    );
    let (output, pushes) = run("0.12.0", "0");
    assert!(!output.status.success());
    assert_eq!(pushes, 1);
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("[remote rejected]") && stderr.contains("refused by a rule"),
        "{stderr}"
    );
}
