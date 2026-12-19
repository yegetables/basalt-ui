use tempfile::TempDir;

use super::*;

#[test]
fn parses_pinned_requirements_and_ignores_comments() {
    let raw = "\
# Server dependencies
numpy==2.5.3
jinja2>=3.1.6 ; python_version >= '3.12'
regex==2026.9.10 # inline comment
-r other.txt
pillow[webp]==12.3.0
";
    assert_eq!(
        parse_requirements_packages(raw),
        vec!["numpy", "jinja2", "regex", "pillow"]
    );
}

#[test]
fn resolves_basalt_root_from_bin_exe_and_top_dir() {
    let dir = TempDir::new().expect("tempdir");
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("mkdir bin");
    let exe = bin_dir.join("basalt.exe");
    std::fs::write(&exe, b"stub").expect("write exe");
    std::fs::write(dir.path().join("requirements.txt"), "regex==1.0\n").expect("write req");

    assert_eq!(resolve_basalt_root(&exe).as_deref(), Some(dir.path()));
    assert_eq!(resolve_basalt_root(dir.path()).as_deref(), Some(dir.path()));
}

#[test]
fn uv_priority_prefers_user_configured_over_path_and_bundled() {
    let dir = TempDir::new().expect("tempdir");
    let user_uv = dir.path().join("custom").join(UV_EXE_NAME);
    let bundled_uv = dir.path().join("tools").join(UV_EXE_NAME);
    std::fs::create_dir_all(user_uv.parent().expect("parent")).expect("mkdir user");
    std::fs::create_dir_all(bundled_uv.parent().expect("parent")).expect("mkdir tools");
    std::fs::write(&user_uv, b"stub").expect("write user uv");
    std::fs::write(&bundled_uv, b"stub").expect("write bundled uv");

    let resolved =
        resolve_uv(Some(&user_uv.to_string_lossy()), Some(&bundled_uv)).expect("user uv");
    assert_eq!(resolved.source, UvSource::UserConfigured);
    assert_eq!(resolved.path, user_uv);

    // Passing the containing directory also resolves `<dir>/uv.exe`.
    let from_dir = resolve_uv(
        Some(&user_uv.parent().expect("parent").to_string_lossy()),
        Some(&bundled_uv),
    )
    .expect("dir uv");
    assert_eq!(from_dir.source, UvSource::UserConfigured);
    assert_eq!(from_dir.path, user_uv);
}

#[test]
fn parses_pyproject_dependencies_with_comments_quotes_and_markers() {
    let raw = r#"
[project]
name = "basalt"
dependencies = [
    "numpy>=2.5.3",
    # server runtime
    'jinja2[extra]>=3.1.6 ; python_version >= "3.12"',
    "pillow[webp]==12.3.0", # inline comment
]

[project.optional-dependencies]
dev = ["pytest==8.0"]
"#;
    let deps = parse_pyproject_dependencies(raw);
    assert_eq!(
        deps,
        vec![
            "numpy>=2.5.3",
            "jinja2[extra]>=3.1.6 ; python_version >= \"3.12\"",
            "pillow[webp]==12.3.0",
        ]
    );
    let names: Vec<String> = deps
        .iter()
        .filter_map(|spec| dependency_package_name(spec))
        .collect();
    assert_eq!(names, vec!["numpy", "jinja2", "pillow"]);

    let inline = "[project]\ndependencies = [\"a>=1\", \"b\"]\n";
    assert_eq!(parse_pyproject_dependencies(inline), vec!["a>=1", "b"]);
    assert!(parse_pyproject_dependencies("[project]\nname = \"x\"\n").is_empty());
}

#[test]
fn pyproject_takes_priority_and_reports_missing_venv() {
    let dir = TempDir::new().expect("tempdir");
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("mkdir bin");
    let exe = bin_dir.join("basalt.exe");
    std::fs::write(&exe, b"stub").expect("write exe");
    std::fs::write(
        dir.path().join("pyproject.toml"),
        "[project]\ndependencies = [\"numpy>=2.0\", \"jinja2\"]\n",
    )
    .expect("write pyproject");
    std::fs::write(dir.path().join("uv.lock"), "version = 1\n").expect("write lock");
    std::fs::write(dir.path().join("requirements.txt"), "legacy==1.0\n").expect("write req");

    assert_eq!(resolve_basalt_root(&exe).as_deref(), Some(dir.path()));
    assert_eq!(resolve_basalt_root(dir.path()).as_deref(), Some(dir.path()));

    let report = inspect_python_env(&exe);
    match report {
        PythonEnvReport::MissingVenv {
            root,
            manifest,
            package_count,
        } => {
            assert_eq!(root, dir.path());
            assert_eq!(package_count, 2);
            assert_eq!(
                manifest,
                DependencyManifest::UvProject {
                    pyproject: dir.path().join("pyproject.toml"),
                    lock: Some(dir.path().join("uv.lock")),
                }
            );
        }
        other => panic!("expected MissingVenv, got {other:?}"),
    }
}

#[test]
fn legacy_requirements_manifest_stays_supported() {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(
        dir.path().join("requirements.txt"),
        "numpy==2.5.3\nregex>=2026.9.10\n",
    )
    .expect("write req");

    let report = inspect_python_env(dir.path());
    match report {
        PythonEnvReport::MissingVenv {
            manifest,
            package_count,
            ..
        } => {
            assert_eq!(package_count, 2);
            assert_eq!(
                manifest,
                DependencyManifest::RequirementsTxt {
                    path: dir.path().join("requirements.txt"),
                }
            );
        }
        other => panic!("expected MissingVenv, got {other:?}"),
    }

    let stub_python = venv_python_path(dir.path());
    std::fs::create_dir_all(stub_python.parent().expect("parent")).expect("mkdir venv");
    std::fs::write(&stub_python, b"not a real python").expect("write stub");
    let missing = inspect_python_env(dir.path());
    match missing {
        PythonEnvReport::MissingPackages { missing, .. } => {
            assert_eq!(missing, vec!["numpy", "regex"]);
        }
        other => panic!("expected MissingPackages, got {other:?}"),
    }
}

#[test]
fn selects_uv_sync_command_for_uv_project() {
    let root = Path::new("C:\\Basalt");
    let uv = root.join("data").join("tools").join("uv.exe");
    let pyproject = root.join("pyproject.toml");

    let with_lock = DependencyManifest::UvProject {
        pyproject: pyproject.clone(),
        lock: Some(root.join("uv.lock")),
    };
    let cmds = build_uv_install_commands(&uv, root, &with_lock, PypiMirror::Tsinghua, true);
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].program, uv);
    assert_eq!(cmds[0].cwd, root);
    assert_eq!(cmds[0].args, vec!["sync", "--no-dev", "--frozen"]);
    assert_eq!(
        cmds[0].env,
        vec![
            (
                "UV_DEFAULT_INDEX".to_owned(),
                "https://pypi.tuna.tsinghua.edu.cn/simple".to_owned()
            ),
            ("UV_LINK_MODE".to_owned(), "copy".to_owned()),
        ]
    );

    let cmds = build_uv_install_commands(&uv, root, &with_lock, PypiMirror::Official, true);
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].args, vec!["sync", "--no-dev", "--locked"]);
    assert_eq!(
        cmds[0].env,
        vec![
            (
                "UV_DEFAULT_INDEX".to_owned(),
                "https://pypi.org/simple".to_owned()
            ),
            ("UV_LINK_MODE".to_owned(), "copy".to_owned()),
        ]
    );

    let without_lock = DependencyManifest::UvProject {
        pyproject,
        lock: None,
    };
    let cmds = build_uv_install_commands(&uv, root, &without_lock, PypiMirror::Ustc, false);
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].args, vec!["sync", "--no-dev"]);
    assert!(!cmds[0].args.iter().any(|arg| arg == "--locked"));
    assert!(
        cmds[0]
            .env
            .iter()
            .any(|(key, value)| key == "UV_DEFAULT_INDEX"
                && value == "https://mirrors.ustc.edu.cn/pypi/simple")
    );
}

#[test]
fn selects_uv_pip_commands_for_requirements_txt() {
    let root = Path::new("C:\\Basalt");
    let uv = root.join("uv.exe");
    let requirements = root.join("requirements.txt");
    let manifest = DependencyManifest::RequirementsTxt {
        path: requirements.clone(),
    };

    let cmds = build_uv_install_commands(&uv, root, &manifest, PypiMirror::Tsinghua, true);
    assert_eq!(cmds.len(), 2);
    assert_eq!(cmds[0].args[0], "venv");
    assert_eq!(cmds[0].args[1], "--python");
    assert_eq!(cmds[0].args[2], "3.12");
    assert_eq!(
        cmds[0].args[3],
        root.join(".venv").to_string_lossy().as_ref()
    );
    assert_eq!(cmds[1].args[0], "pip");
    assert_eq!(cmds[1].args[1], "install");
    assert!(cmds[1].args.iter().any(|arg| arg == "-r"));
    assert!(
        cmds[1]
            .args
            .iter()
            .any(|arg| arg == requirements.to_string_lossy().as_ref())
    );
    assert!(
        cmds[1].args.windows(2).any(|pair| pair[0] == "--index-url"
            && pair[1] == "https://pypi.tuna.tsinghua.edu.cn/simple")
    );

    let cmds = build_uv_install_commands(&uv, root, &manifest, PypiMirror::Official, false);
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].args[0], "pip");
    assert_eq!(cmds[0].args[1], "install");
}

#[test]
fn builds_pip_install_args_for_both_manifests() {
    let dir = TempDir::new().expect("tempdir");
    let req = dir.path().join("requirements.txt");
    std::fs::write(&req, "regex==1.0\n").expect("write req");
    let req_manifest = DependencyManifest::RequirementsTxt { path: req.clone() };
    let args = build_pip_install_args(&req_manifest, PypiMirror::Tsinghua).expect("args");
    assert_eq!(
        args,
        vec![
            "-m",
            "pip",
            "install",
            "-r",
            req.to_string_lossy().as_ref(),
            "-i",
            "https://pypi.tuna.tsinghua.edu.cn/simple",
        ]
    );

    let pyproject = dir.path().join("pyproject.toml");
    std::fs::write(
        &pyproject,
        "[project]\ndependencies = [\"numpy>=2.0\", \"jinja2 ; python_version >= '3.12'\"]\n",
    )
    .expect("write pyproject");
    let uv_manifest = DependencyManifest::UvProject {
        pyproject,
        lock: None,
    };
    let args = build_pip_install_args(&uv_manifest, PypiMirror::Ustc).expect("args");
    assert_eq!(
        args,
        vec![
            "-m",
            "pip",
            "install",
            "numpy>=2.0",
            "jinja2 ; python_version >= '3.12'",
            "-i",
            "https://mirrors.ustc.edu.cn/pypi/simple",
        ]
    );
}
