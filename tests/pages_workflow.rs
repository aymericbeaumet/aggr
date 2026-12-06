//! The reusable workflow runs in the reader's checkout, so exercise its embedded deployment
//! step directly with the upload receipt and the same replies the Pages API returns.
use serde_json::Value;

fn steps() -> Vec<Value> {
    let workflow = std::fs::read_to_string(".github/workflows/aggr.yml").unwrap();
    let doc: Value = serde_yaml_ng::from_str(&workflow).unwrap();
    doc["jobs"]["aggr"]["steps"].as_array().unwrap().clone()
}

#[test]
fn pages_deploys_the_receipt_from_this_attempt_and_keeps_artifact_only_mode() {
    let steps = steps();
    let position = |id| steps.iter().position(|step| step["id"] == id).unwrap();
    let upload = position("pages-artifact");
    let deploy = position("deploy");
    assert!(upload < deploy);
    assert_eq!(steps[upload]["if"], "inputs.pages");
    assert!(
        steps[upload]["uses"]
            .as_str()
            .unwrap()
            .starts_with("actions/upload-pages-artifact@")
    );
    assert_eq!(steps[upload]["with"]["path"], "_site");
    assert!(
        steps[upload]["with"]["name"]
            .as_str()
            .unwrap()
            .contains("github.run_attempt")
    );
    assert_eq!(steps[deploy]["if"], "inputs.pages");
    assert_eq!(
        steps[deploy]["env"]["ARTIFACT_ID"],
        "${{ steps.pages-artifact.outputs.artifact_id }}"
    );
    assert!(steps.iter().any(|step| {
        step["uses"]
            .as_str()
            .is_some_and(|action| action.starts_with("actions/upload-artifact@"))
            && step["if"]
                .as_str()
                .is_some_and(|condition| condition.contains("!inputs.pages"))
            && step["with"]["path"] == "_site"
    }));
    for step in &steps[..deploy] {
        if step["id"] == "media-cache-after"
            || step["name"] == "Report local storage"
            || step["uses"]
                .as_str()
                .is_some_and(|action| action.starts_with("actions/cache/save@"))
        {
            assert_eq!(
                step["continue-on-error"], true,
                "optional work gates deployment: {step}"
            );
        }
    }
}

#[cfg(unix)]
mod execution {
    use super::*;
    use serde_json::json;
    use std::{env, fs, os::unix::fs::symlink, process::Command};

    // A command substitution has its own shell state; keep the request and poll count on disk.
    // The mock recognizes only the exact deployment API routes. Artifact listing always fails.
    const DOUBLES: &str = r#"
curl() {
    [[ "$*" == *"Authorization: Bearer request-secret"* && "$*" == *"$ACTIONS_ID_TOKEN_REQUEST_URL"* ]] || return 30
    printf '%s\n' "$OIDC_RESPONSE"
}
gh() {
    local method=GET endpoint='' arg previous='' query=''
    for arg in "$@"; do
        [[ "$previous" != --method && "$previous" != -X ]] || method=$arg
        [[ "$previous" != --jq && "$previous" != -q ]] || query=$arg
        case "$arg" in repos/*) endpoint=$arg ;; esac
        previous=$arg
    done
    local root="repos/$GITHUB_REPOSITORY/pages/deployments"
    printf '%s %s\n' "$method" "$endpoint" >> calls
    case "$method:$endpoint" in
        POST:"$root")
            cat >> request
            [[ -n "$CREATE_RESPONSE" ]] || return 1
            printf '%s\n' "$CREATE_RESPONSE" ;;
        GET:"$root/37")
            local count=0
            if [[ -e polls ]]; then read -r count < polls; fi
            printf '%s\n' "$((count + 1))" > polls
            local status=$FINAL_STATUS
            if [[ $FINAL_STATUS == recover ]]; then
                case $count in 0) return 1 ;; 1) status=building ;; *) status=succeed ;; esac
            elif [[ $FINAL_STATUS == unavailable ]]; then return 1
            fi
            if [[ -n $query ]]; then [[ $query == .status ]] && printf '%s\n' "$status"
            else jq -n --arg status "$status" '{status:$status}'; fi ;;
        POST:"$root/37/cancel") : ;;
        *) printf 'unexpected gh call: %s\n' "$*" >&2; return 31 ;;
    esac
}
timeout() { shift; "$@"; }
sleep() {
    if [[ $FINAL_STATUS == interrupt ]]; then kill -TERM "$$"; fi
    if [[ $FINAL_STATUS == unavailable || $FINAL_STATUS == building ]]; then SECONDS=$((SECONDS+601)); fi
    sleeps=$((${sleeps:-0}+1))
    if (( sleeps > 5 )); then echo "unbounded polling" >&2; exit 32; fi
}
"#;

    const CREATED: &str = r#"{"id":"37","page_url":"https://reader.example/"}"#;
    const TOKEN: &str = r#"{"value":"issued-oidc-token"}"#;
    const ENDPOINT: &str = "repos/fixture/reader/pages/deployments";

    struct Run {
        ok: bool,
        log: String,
        output: String,
        calls: Vec<String>,
        request: Option<Value>,
    }

    fn run(receipt: &str, token: &str, created: &str, status: &str) -> Run {
        let steps = steps();
        let deploy = steps.iter().find(|s| s["id"] == "deploy").unwrap();
        let script = deploy["run"]
            .as_str()
            .expect("the workflow must deploy its upload receipt");
        let dir = tempfile::tempdir().unwrap();
        let output_path = dir.path().join("output");
        // Only jq and cat may execute outside Bash. A change that bypasses a function
        // double must never reach the developer's gh credentials or the network.
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let jq = env::split_paths(&env::var_os("PATH").unwrap())
            .map(|path| path.join("jq"))
            .find(|path| path.is_file())
            .expect("install the mise-pinned jq for Pages workflow tests");
        symlink(jq, bin.join("jq")).unwrap();
        symlink("/bin/cat", bin.join("cat")).unwrap();
        let result = Command::new("/bin/bash")
            .args(["-c", &format!("{DOUBLES}\n{script}")])
            .current_dir(dir.path())
            .env_clear()
            .env("PATH", bin)
            .env("ARTIFACT_ID", receipt)
            .env("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "request-secret")
            .env(
                "ACTIONS_ID_TOKEN_REQUEST_URL",
                "https://oidc.invalid/token?audience=pages",
            )
            .env("GITHUB_REPOSITORY", "fixture/reader")
            .env("GITHUB_API_URL", "https://api.example")
            .env("GITHUB_SHA", "1234567890abcdef1234567890abcdef12345678")
            .env("GH_TOKEN", "fixture-token")
            .env("GITHUB_OUTPUT", &output_path)
            .env("OIDC_RESPONSE", token)
            .env("CREATE_RESPONSE", created)
            .env("FINAL_STATUS", status)
            .output()
            .unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            !log.contains("issued-oidc-token") && !log.contains("request-secret"),
            "credentials reached the log"
        );
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap_or_default();
        Run {
            ok: result.status.success(),
            log,
            output: fs::read_to_string(output_path).unwrap_or_default(),
            calls: calls.lines().map(str::to_owned).collect(),
            request: fs::read(dir.path().join("request"))
                .ok()
                .filter(|body| !body.is_empty())
                .map(|body| serde_json::from_slice(&body).unwrap()),
        }
    }

    #[test]
    fn transient_status_failure_recovers_without_listing_or_creating_again() {
        let run = run("2873410042", TOKEN, CREATED, "recover");
        assert!(run.ok, "{}", run.log);
        let poll = format!("GET {ENDPOINT}/37");
        assert_eq!(
            run.calls,
            [format!("POST {ENDPOINT}"), poll.clone(), poll.clone(), poll]
        );
        assert_eq!(
            run.request.unwrap(),
            json!({
                "artifact_id":2_873_410_042_u64,
                "pages_build_version":"1234567890abcdef1234567890abcdef12345678",
                "oidc_token":"issued-oidc-token",
            })
        );
        assert_eq!(run.output.trim(), "page_url=https://reader.example/");
    }

    #[test]
    fn pages_status_url_identifies_the_accepted_deployment() {
        let created = r#"{"status_url":"https://api.example/repos/fixture/reader/pages/deployments/37","page_url":"https://reader.example/"}"#;
        let run = run("42", TOKEN, created, "succeed");
        assert!(run.ok, "{}", run.log);
        assert_eq!(
            run.calls,
            [format!("POST {ENDPOINT}"), format!("GET {ENDPOINT}/37")]
        );
        assert_eq!(run.output.trim(), "page_url=https://reader.example/");
    }

    #[test]
    fn invalid_receipts_and_missing_tokens_never_submit() {
        for (receipt, token) in [
            ("", TOKEN),
            ("0", TOKEN),
            ("bad", TOKEN),
            ("42", "{}"),
            ("42", r#"{"value":""}"#),
        ] {
            let run = run(receipt, token, CREATED, "succeed");
            assert!(
                !run.ok && run.calls.is_empty() && run.output.is_empty(),
                "{receipt}: {:?} {}",
                run.calls,
                run.log
            );
        }
    }

    #[test]
    fn failed_creation_or_an_unusable_deployment_receipt_never_polls_or_resubmits() {
        for created in ["", r#"{"page_url":"https://reader.example/"}"#] {
            let run = run("42", TOKEN, created, "succeed");
            assert!(!run.ok && run.output.is_empty(), "{}", run.log);
            assert_eq!(run.calls, [format!("POST {ENDPOINT}")]);
        }
    }

    #[test]
    fn terminal_failures_and_status_timeouts_do_not_cancel_an_accepted_deployment() {
        for status in [
            "deployment_failed",
            "deployment_content_failed",
            "deployment_cancelled",
            "deployment_lost",
            "building",
            "unavailable",
        ] {
            let run = run("42", TOKEN, CREATED, status);
            assert!(!run.ok && run.output.is_empty(), "{status}: {}", run.log);
            assert_eq!(run.calls.first(), Some(&format!("POST {ENDPOINT}")));
            let poll = format!("GET {ENDPOINT}/37");
            assert!(
                run.calls.len() >= 2 && run.calls[1..].iter().all(|call| call == &poll),
                "{status}: {:?}",
                run.calls
            );
            assert!(
                !run.log.contains("unbounded polling"),
                "{status}: {}",
                run.log
            );
            if matches!(status, "unavailable" | "building") {
                assert!(
                    run.log
                        .contains(&format!("https://api.example/{ENDPOINT}/37")),
                    "{}",
                    run.log
                );
            } else {
                assert_eq!(run.calls.len(), 2, "{status}: {:?}", run.calls);
                assert!(run.log.contains(status), "{}", run.log);
            }
        }
    }

    #[test]
    fn operator_interrupt_cancels_the_accepted_deployment() {
        let run = run("42", TOKEN, CREATED, "interrupt");
        assert!(!run.ok && run.output.is_empty(), "{}", run.log);
        assert_eq!(
            run.calls,
            [
                format!("POST {ENDPOINT}"),
                format!("GET {ENDPOINT}/37"),
                format!("POST {ENDPOINT}/37/cancel")
            ]
        );
    }
}
