use super::*;

/// File tools refuse every protected path; a shell reads only `~/.ssh` of
/// them (SSH Git), and an external agent is kept only out of the daemon's own.
#[test]
fn of_the_protected_paths_a_shell_reads_only_the_ssh_keys() {
    let paths = RuntimePaths::resolve("/owner/.miumiu");
    let protected = protected_paths(&paths, Some(Path::new("/owner")));
    let of = |protection| -> Vec<PathBuf> {
        protected
            .iter()
            .filter(|entry| entry.protection == protection)
            .map(|entry| entry.path.clone())
            .collect()
    };
    assert_eq!(
        of(Protection::DaemonOwned),
        [PathBuf::from("/owner/.miumiu")]
    );
    let credentials = [
        ".codex",
        ".aws",
        ".gnupg",
        ".config/gcloud",
        ".gemini",
        ".claude",
        ".claude.json",
        ".netrc",
    ];
    assert_eq!(
        of(Protection::Credential),
        credentials.map(|name| Path::new("/owner").join(name))
    );
    assert_eq!(
        of(Protection::ShellReadable),
        [PathBuf::from("/owner/.ssh")]
    );
    assert_eq!(protected_paths(&paths, None).len(), 1);
    assert_eq!(
        exempt_paths(&paths),
        [PathBuf::from("/owner/.miumiu/workspace")]
    );
}

/// The data root is protected as a whole: what no list names, the config staged
/// before its rename, a backup an older version left, the desktop's log and data,
/// is as far out of a confined process's reach (an external agent's too) as
/// `config.json`, while the default workspace in it works for the file tools and
/// a shell alike. Runs the real `sandbox-exec`.
#[tokio::test]
async fn the_data_root_but_its_default_workspace_is_out_of_every_confined_process() {
    use crate::tools::sandbox::Sandbox;
    let tmp = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::resolve(tmp.path().join(".miumiu").to_str().unwrap());
    paths.bootstrap_directories().unwrap();
    let root = Path::new(&paths.root);
    let workspace = PathBuf::from(&paths.default_workspace);
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(root.join("desktop")).unwrap();
    for (name, text) in [
        ("config.json", "sk-config"),
        (".config-1.tmp", "sk-staged"),
        ("config.1.bak", "sk-legacy"),
        ("miumiu.log", "sk-log"),
    ] {
        std::fs::write(root.join(name), text).unwrap();
    }
    let protected = protected_paths(&paths, Some(&tmp.path().join("home")));
    let processes = crate::tools::confinement::ProcessPolicy::default();
    let sandbox = Sandbox::protecting(
        workspace.clone(),
        Default::default(),
        &protected,
        &exempt_paths(&paths),
        processes,
    )
    .unwrap();
    let around = sandbox
        .rebind(tmp.path().to_path_buf(), Default::default())
        .unwrap();
    assert!(around.jail(".miumiu/workspace/notes.txt").is_ok());
    for refused in [
        ".miumiu/config.1.bak",
        ".miumiu/.config-1.tmp",
        ".miumiu/desktop/x",
        ".miumiu/miumiu.log",
    ] {
        assert!(
            around
                .jail(refused)
                .unwrap_err()
                .to_string()
                .contains("protected"),
            "{refused}"
        );
    }
    let run = |confinement: crate::tools::confinement::Confinement,
               cwd: PathBuf,
               script: String| async move {
        let output = confinement
            .command("/bin/sh")
            .arg("-c")
            .arg(script)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(cwd)
            .output()
            .await
            .unwrap();
        (
            output.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )
    };
    // Swapping the workspace for a symlink into the data root would make it what
    // the next startup exempts, so the workspace itself stays in place.
    let swap = format!(
        "mv {0} {1}/moved || rm -r {0}",
        workspace.display(),
        tmp.path().display()
    );
    for confinement in [
        sandbox.shell_confinement(None).unwrap(),
        sandbox.agent_confinement().unwrap(),
    ] {
        for denied in [
            "cat ../config.json",
            "cat ../config.1.bak",
            "cat ../.config-1.tmp",
            "ln ../.config-1.tmp kept && cat kept",
            "cat ../miumiu.log",
            "touch ../desktop/x",
            "ls ..",
            &swap,
        ] {
            let (ok, output) =
                run(confinement.clone(), workspace.clone(), denied.to_string()).await;
            assert!(
                !ok && output.contains("Operation not permitted") && !output.contains("sk-"),
                "{denied}: {output}"
            );
        }
        let (ok, output) = run(
            confinement,
            workspace.clone(),
            "cd . && realpath . && echo x > a && mkdir d && mv a d/b && cat d/b && rm -r d".into(),
        )
        .await;
        assert!(ok && output.ends_with("x\n"), "{output}");
    }
    // Were it swapped anyway (by the owner, or while no confinement held it), a
    // startup over the symlink exempts its own path, not where it points.
    std::fs::write(
        root.join("state-v2/memory-operator-v9.capability"),
        "sk-capability",
    )
    .unwrap();
    std::fs::rename(&workspace, tmp.path().join("moved")).unwrap();
    for target in [root.to_path_buf(), root.join("state-v2")] {
        let _ = std::fs::remove_file(&workspace);
        std::os::unix::fs::symlink(&target, &workspace).unwrap();
        let processes = crate::tools::confinement::ProcessPolicy::default();
        let swapped = Sandbox::protecting(
            workspace.clone(),
            Default::default(),
            &protected,
            &exempt_paths(&paths),
            processes,
        )
        .unwrap();
        for name in ["config.json", "memory-operator-v9.capability", "notes.txt"] {
            assert!(
                swapped
                    .jail(name)
                    .unwrap_err()
                    .to_string()
                    .contains("protected"),
                "{name} through {}",
                target.display()
            );
        }
        let (ok, output) = run(
            swapped.shell_confinement(None).unwrap(),
            target.clone(),
            "cat config.json || cat memory-operator-v9.capability".into(),
        )
        .await;
        assert!(
            !ok && output.contains("Operation not permitted") && !output.contains("sk-"),
            "{}: {output}",
            target.display()
        );
    }
}
