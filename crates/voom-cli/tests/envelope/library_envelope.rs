#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration tests favor unwrap/panic over plumbing Result<()> through every assertion"
)]

use std::process::Command;

use secrecy::ExposeSecret as _;
use serde_json::Value;
use tempfile::TempDir;
use voom_control_plane::ControlPlane;
use voom_control_plane::workers::RegisterNodeInput;
use voom_core::NodeKind;
use voom_test_support::TempDatabase;

mod library_envelope {
    use super::*;

    struct Fixture {
        _tmp: TempDatabase,
        url: String,
    }

    async fn fixture() -> Fixture {
        let tmp = TempDatabase::new().unwrap();
        let url = voom_store::test_support::sqlite_url_for(tmp.path());
        voom_store::init(&url).await.unwrap();
        let cp = ControlPlane::open(&url).await.unwrap();
        let owner = cp
            .register_node(RegisterNodeInput {
                name: "library-envelope-owner".to_owned(),
                kind: NodeKind::Local,
                heartbeat_ttl_seconds: 60,
                metadata: serde_json::json!({}),
            })
            .await
            .unwrap();
        cp.heartbeat_node(owner.node.id, owner.token.expose_secret())
            .await
            .unwrap();
        Fixture { _tmp: tmp, url }
    }

    fn voom(url: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_voom"));
        command.args(["--database-url", url]);
        command
    }

    fn run(url: &str, args: &[&str]) -> (i32, Value) {
        let output = voom(url).args(args).output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let json = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("stdout must be one JSON envelope; got {stdout:?}: {e}"));
        (output.status.code().unwrap(), json)
    }

    fn redact(json: &mut Value) {
        json["local"]["db_url"] = Value::String("[db-url]".to_owned());
        json["local"]["config_path"] = Value::String("[config-path]".to_owned());
        redact_walk(&mut json["data"]);
    }

    /// Timestamps and canonical filesystem paths are environment-specific;
    /// replace them recursively so snapshots stay stable.
    fn redact_walk(node: &mut Value) {
        match node {
            Value::Object(map) => {
                for (key, value) in map.iter_mut() {
                    if key == "created_at" || key == "updated_at" {
                        *value = Value::String("[ts]".to_owned());
                    } else if matches!(
                        key.as_str(),
                        "canonical_path" | "display_path" | "provider_locator" | "display_locator"
                    ) {
                        *value = Value::String("[path]".to_owned());
                    } else {
                        redact_walk(value);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(redact_walk),
            _ => {}
        }
    }

    fn library_and_root(url: &str) -> (String, TempDir) {
        let (code, _) = run(
            url,
            &[
                "library",
                "add",
                "--slug",
                "films",
                "--display-name",
                "Films",
                "--media-kind",
                "movie",
            ],
        );
        assert_eq!(code, 0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_owned();
        let (code, _) = run(
            url,
            &[
                "library",
                "root",
                "add",
                "--library-id",
                "1",
                "--owner-node-id",
                "1",
                "--provider",
                "local_filesystem",
                "--provider-locator",
                &path,
            ],
        );
        assert_eq!(code, 0);
        (path, dir)
    }

    #[tokio::test]
    async fn library_add_outputs_record() {
        let fx = fixture().await;
        let (code, mut json) = run(
            &fx.url,
            &[
                "library",
                "add",
                "--slug",
                "films",
                "--display-name",
                "Films",
                "--media-kind",
                "movie",
                "--description",
                "home movies",
            ],
        );
        assert_eq!(code, 0);
        assert_eq!(json["command"], "library");
        assert_eq!(json["status"], "ok");
        redact(&mut json);
        insta::assert_json_snapshot!("library_add_outputs_record", json);
    }

    #[tokio::test]
    async fn library_list_and_update_and_disable() {
        let fx = fixture().await;
        run(
            &fx.url,
            &[
                "library",
                "add",
                "--slug",
                "films",
                "--display-name",
                "Films",
            ],
        );

        let (code, mut list) = run(&fx.url, &["library", "list"]);
        assert_eq!(code, 0);
        redact(&mut list);
        insta::assert_json_snapshot!("library_list", list);

        let (code, updated) = run(
            &fx.url,
            &[
                "library",
                "update",
                "--library-id",
                "1",
                "--display-name",
                "Renamed",
            ],
        );
        assert_eq!(code, 0);
        assert_eq!(updated["data"]["display_name"], "Renamed");

        let (code, disabled) = run(&fx.url, &["library", "disable", "--library-id", "1"]);
        assert_eq!(code, 0);
        assert_eq!(disabled["data"]["enabled"], false);
    }

    #[tokio::test]
    async fn library_show_missing_is_not_found() {
        let fx = fixture().await;
        let (code, mut json) = run(&fx.url, &["library", "show", "--library-id", "42"]);
        assert_eq!(code, 2);
        assert_eq!(json["error"]["code"], "NOT_FOUND");
        redact(&mut json);
        insta::assert_json_snapshot!("library_show_missing_is_not_found", json);
    }

    #[tokio::test]
    async fn library_remove_refuses_durable_root() {
        let fx = fixture().await;
        library_and_root(&fx.url);
        let (code, refused) = run(&fx.url, &["library", "remove", "--library-id", "1"]);
        assert_eq!(code, 2);
        assert_eq!(refused["error"]["code"], "CONFLICT");
        // Durable root identity is retained rather than cascade-deleted.
        let (code, roots) = run(&fx.url, &["library", "root", "list"]);
        assert_eq!(code, 0);
        assert_eq!(roots["data"]["roots"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn root_add_outputs_record() {
        let fx = fixture().await;
        let (_, dir) = library_and_root(&fx.url);
        let _ = &dir;
        let (code, mut json) = run(&fx.url, &["library", "root", "show", "--root-id", "1"]);
        assert_eq!(code, 0);
        assert_eq!(json["command"], "library");
        redact(&mut json);
        insta::assert_json_snapshot!("root_show_outputs_record", json);
    }

    #[tokio::test]
    async fn root_patterns_are_set_refused_and_removed() {
        let fx = fixture().await;
        let (_, _dir) = library_and_root(&fx.url);
        let update = ["library", "root", "update", "--root-id", "1"];
        let with = |more: &[&str]| run(&fx.url, &[&update[..], more].concat());

        let (code, set) = with(&["--include-glob", "movies", "--exclude-glob", "trash"]);
        assert_eq!(code, 0, "{set}");
        assert_eq!(set["data"]["include_globs"], serde_json::json!(["movies"]));

        let (code, refused) = with(&["--exclude-glob", "/trash"]);
        assert_ne!(code, 0);
        assert_eq!(refused["error"]["code"], "CONFIG_INVALID", "{refused}");

        let (code, cleared) = with(&["--clear-exclude-globs"]);
        assert_eq!(code, 0, "{cleared}");
        assert_eq!(cleared["data"]["exclude_globs"], serde_json::json!([]));
        assert_eq!(
            cleared["data"]["include_globs"],
            serde_json::json!(["movies"])
        );
        let (_, cleared) = with(&["--clear-include-globs"]);
        assert_eq!(cleared["data"]["include_globs"], serde_json::json!([]));
    }

    /// Root 1 may not stage to `target` until `target` has its own output default; the
    /// refusal names the command that sets one, and running it succeeds.
    fn staging_default_requires_target_output(url: &str, target: &str) {
        let (code, refused) = run(
            url,
            &[
                "library",
                "root",
                "update",
                "--root-id",
                "1",
                "--staging-root",
                target,
            ],
        );
        assert_eq!(code, 2, "{refused}");
        assert_eq!(refused["error"]["code"], "CONFLICT");
        let set_output = [
            "library",
            "root",
            "update",
            "--root-id",
            target,
            "--output-root",
            target,
        ];
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(&set_output[..6].join(" ")), "{refused}");
        let (code, updated) = run(url, &set_output);
        assert_eq!(code, 0, "{updated}");
    }

    #[tokio::test]
    async fn root_defaults_clear_independently_then_allow_retirement() {
        let fx = fixture().await;
        let (_path, _dir) = library_and_root(&fx.url);
        let target_dir = tempfile::tempdir().unwrap();
        let (code, target) = run(
            &fx.url,
            &[
                "library",
                "root",
                "add",
                "--library-id",
                "1",
                "--owner-node-id",
                "1",
                "--provider",
                "local_filesystem",
                "--provider-locator",
                target_dir.path().to_str().unwrap(),
            ],
        );
        assert_eq!(code, 0, "{target}");
        let target_id = target["data"]["root_id"].as_u64().unwrap();
        let target_arg = target_id.to_string();
        staging_default_requires_target_output(&fx.url, &target_arg);
        let (code, set) = run(
            &fx.url,
            &[
                "library",
                "root",
                "update",
                "--root-id",
                "1",
                "--output-root",
                &target_arg,
                "--staging-root",
                &target_arg,
                "--backup-root",
                &target_arg,
            ],
        );
        assert_eq!(code, 0, "{set}");
        let fields = [
            "default_output_root_id",
            "default_staging_root_id",
            "default_backup_root_id",
        ];
        let (code, unchanged) = run(
            &fx.url,
            &[
                "library",
                "root",
                "update",
                "--root-id",
                "1",
                "--stability-seconds",
                "9",
            ],
        );
        assert_eq!(code, 0, "{unchanged}");
        for field in fields {
            assert_eq!(set["data"][field], target_id);
            assert_eq!(unchanged["data"][field], target_id);
        }
        let (code, blocked) = run(
            &fx.url,
            &["library", "root", "retire", "--root-id", &target_arg],
        );
        assert_eq!(code, 2);
        assert_eq!(blocked["error"]["code"], "CONFLICT");
        for (index, flag) in [
            "--clear-output-root",
            "--clear-staging-root",
            "--clear-backup-root",
        ]
        .into_iter()
        .enumerate()
        {
            let (code, cleared) = run(
                &fx.url,
                &["library", "root", "update", "--root-id", "1", flag],
            );
            assert_eq!(code, 0, "{cleared}");
            let (code, persisted) = run(&fx.url, &["library", "root", "show", "--root-id", "1"]);
            assert_eq!(code, 0, "{persisted}");
            for (field_index, field) in fields.iter().enumerate() {
                let expected = if field_index <= index {
                    Value::Null
                } else {
                    target_id.into()
                };
                assert_eq!(cleared["data"][field], expected);
                assert_eq!(persisted["data"][field], expected);
            }
            assert_eq!(persisted["data"]["stability_seconds"], 9);
        }
        let (code, retired) = run(
            &fx.url,
            &["library", "root", "retire", "--root-id", &target_arg],
        );
        assert_eq!(code, 0, "{retired}");
        assert_eq!(retired["data"]["state"], "retired");
    }

    #[test]
    fn root_defaults_clear_conflicts_are_bad_args() {
        for (set, clear) in [
            ("--output-root", "--clear-output-root"),
            ("--staging-root", "--clear-staging-root"),
            ("--backup-root", "--clear-backup-root"),
        ] {
            for tail in [[set, "2", clear], [clear, set, "2"]] {
                let mut args = vec!["library", "root", "update", "--root-id", "1"];
                args.extend(tail);
                let (code, error) = run("sqlite:///unavailable-root-defaults-test.db", &args);
                assert_eq!(code, 1, "{error}");
                assert_eq!(error["status"], "error");
                assert_eq!(error["error"]["code"], "BAD_ARGS");
                let message = error["error"]["message"].as_str().unwrap();
                assert!(message.contains("cannot be used with"), "{message}");
                assert!(message.contains(set), "{message}");
                assert!(message.contains(clear), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn root_retire_preserves_identity() {
        let fx = fixture().await;
        let (_path, _dir) = library_and_root(&fx.url);

        let (code, retired) = run(&fx.url, &["library", "root", "retire", "--root-id", "1"]);
        assert_eq!(code, 0);
        assert_eq!(retired["data"]["state"], "retired");
        assert_eq!(retired["data"]["enabled"], false);
        assert_eq!(retired["data"]["root_id"], 1);
    }

    #[tokio::test]
    async fn root_add_missing_library_is_not_found() {
        let fx = fixture().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_owned();
        let (code, mut json) = run(
            &fx.url,
            &[
                "library",
                "root",
                "add",
                "--library-id",
                "99",
                "--owner-node-id",
                "1",
                "--provider",
                "local_filesystem",
                "--provider-locator",
                &path,
            ],
        );
        assert_eq!(code, 2);
        assert_eq!(json["error"]["code"], "NOT_FOUND");
        redact(&mut json);
        insta::assert_json_snapshot!("root_add_missing_library_is_not_found", json);
    }

    #[tokio::test]
    async fn root_add_duplicate_is_conflict() {
        let fx = fixture().await;
        let (path, _dir) = library_and_root(&fx.url);
        let (code, json) = run(
            &fx.url,
            &[
                "library",
                "root",
                "add",
                "--library-id",
                "1",
                "--owner-node-id",
                "1",
                "--provider",
                "local_filesystem",
                "--provider-locator",
                &path,
            ],
        );
        assert_eq!(code, 2);
        assert_eq!(json["error"]["code"], "CONFLICT");
    }

    #[tokio::test]
    async fn scan_root_disabled_is_blocked() {
        let fx = fixture().await;
        library_and_root(&fx.url);
        run(&fx.url, &["library", "root", "disable", "--root-id", "1"]);
        let (code, mut json) = run(&fx.url, &["scan", "--root", "1", "--no-wait"]);
        assert_eq!(code, 2);
        assert_eq!(json["command"], "scan");
        assert_eq!(json["error"]["code"], "BLOCKED");
        assert_eq!(json["data"]["status"], "blocked");
        assert_eq!(json["data"]["reason"], "root_disabled");
        redact(&mut json);
        insta::assert_json_snapshot!("scan_root_disabled_is_blocked", json);
    }

    #[tokio::test]
    async fn scan_root_missing_is_not_found() {
        let fx = fixture().await;
        let (code, json) = run(&fx.url, &["scan", "--root", "7", "--no-wait"]);
        assert_eq!(code, 2);
        assert_eq!(json["error"]["code"], "NOT_FOUND");
    }

    #[tokio::test]
    async fn scan_requires_root() {
        let fx = fixture().await;
        let output = voom(&fx.url).arg("scan").output().unwrap();
        // clap rejects a scan without the required --root at parse time (exit 1).
        assert_eq!(output.status.code(), Some(1));
    }

    #[tokio::test]
    async fn set_default_scoring_profile_links_and_clears() {
        let fx = fixture().await;
        let (_, lib) = run(
            &fx.url,
            &[
                "library",
                "add",
                "--slug",
                "films",
                "--display-name",
                "Films",
            ],
        );
        let id = lib["data"]["library_id"].as_u64().unwrap().to_string();

        // Unknown profile is refused.
        let (code, json) = run(
            &fx.url,
            &[
                "library",
                "set-default-scoring-profile",
                "--library-id",
                &id,
                "--scoring-profile",
                "ghost",
            ],
        );
        assert_eq!(code, 2);
        assert_eq!(json["error"]["code"], "NOT_FOUND");

        run(
            &fx.url,
            &[
                "scoring-profile",
                "create",
                "--name",
                "balanced",
                "--definition",
                "{}",
            ],
        );
        let (code, json) = run(
            &fx.url,
            &[
                "library",
                "set-default-scoring-profile",
                "--library-id",
                &id,
                "--scoring-profile",
                "balanced",
            ],
        );
        assert_eq!(code, 0);
        assert_eq!(json["data"]["default_scoring_profile_name"], "balanced");

        let (code, json) = run(
            &fx.url,
            &[
                "library",
                "set-default-scoring-profile",
                "--library-id",
                &id,
                "--clear",
            ],
        );
        assert_eq!(code, 0);
        assert!(json["data"].get("default_scoring_profile_name").is_none());
    }
}
