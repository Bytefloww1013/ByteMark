use std::fs;
use std::path::PathBuf;

use action_github::redact::{REDACTED, is_secret_env_var, redact_text, redacted_stderr_detail};
use action_github::types::ActionEnv;
use serde_json::Value;

fn env_with(name: &str, value: &str) -> ActionEnv {
    ActionEnv::from_pairs([(name.to_string(), value.to_string())])
}

fn detail(env: &ActionEnv, stderr: &str) -> String {
    redacted_stderr_detail(stderr.as_bytes(), env)
}

#[test]
fn shared_redaction_cases_match_the_table_marker() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tests/fixtures/run_trace/redaction-cases.json");
    let table: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let tokens: Vec<(String, String)> = table["tokens"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, parts)| {
            let token: String = parts
                .as_array()
                .unwrap()
                .iter()
                .map(|part| match part {
                    Value::String(text) => text.clone(),
                    Value::Array(unit) => unit[0]
                        .as_str()
                        .unwrap()
                        .repeat(unit[1].as_u64().unwrap() as usize),
                    other => panic!("token {name}: bad part {other}"),
                })
                .collect();
            (format!("{{{{{name}}}}}"), token)
        })
        .collect();
    let fill = |text: &str| {
        let mut text = text.to_string();
        for (placeholder, token) in &tokens {
            text = text.replace(placeholder.as_str(), token);
        }
        assert!(!text.contains("{{"), "unknown token in {text}");
        text
    };

    // The shared table expects whole-block masking for private keys. Python log mode, which the
    // Action uses, keeps private-key labels and key runs, and hides GitHub tokens glued to a word.
    // The two glued-token rows override the trace table the way tests/test_log_redaction.py does.
    // This Rust port keeps the table's whole-block private-key result and follows log mode for
    // GitHub tokens.
    let env = ActionEnv::default();
    let mut failures = Vec::new();
    let mut count = 0;
    for case in table["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let text = fill(case["text"].as_str().unwrap());
        if case["escape"] == true {
            assert!(text.contains('\\'), "{id} holds no backslash");
        }
        let want = match case["kind"].as_str().unwrap() {
            "redact" => fill(case["want"].as_str().unwrap()).replace("[REDACTED]", REDACTED),
            "keep" => {
                assert!(case.get("want").is_none(), "{id}");
                text.clone()
            }
            kind => panic!("{id}: unknown kind {kind}"),
        };
        let want = match id {
            "ghp-after-a-letter" => "x***".to_string(),
            "ghp-inside-a-word" => "not***".to_string(),
            _ => want,
        };
        let got = redact_text(&text, &env);
        if got != want {
            failures.push(format!("{id}: got {got:?} want {want:?}"));
        }
        count += 1;
    }
    assert!(count >= 100, "{count} cases");
    assert!(
        failures.is_empty(),
        "{} of {count} rows fail:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn secret_env_var_names_follow_the_scrub_set() {
    let cases = [
        ("GH_TOKEN", true),
        ("GITHUB_TOKEN", true),
        ("MY_SECRET", true),
        ("DB_PASSWORD", true),
        ("PASSWD_X", true),
        ("PAT", true),
        ("GITHUB_PAT", true),
        ("AWS_CREDENTIAL", true),
        ("MY_CREDENTIALS", true),
        ("AUTH_HEADER", true),
        ("github_token_lower", true),
        ("TOKEN_COUNT", true),
        ("ANTHROPIC_API_KEY", true),
        ("OPENAI_API_KEY", true),
        ("GOOGLE_GENERATIVE_AI_API_KEY", true),
        ("OPENCODE_API_KEY", true),
        ("SERVICE_KEY", true),
        ("SERVICE_KEY_ID", true),
        ("PATH", false),
        ("GITHUB_REPOSITORY", false),
        ("AUTHOR", false),
        ("TOKENIZER", false),
        ("KEY", false),
        ("API_KEY_NOT", false),
        ("MONKEY", false),
        ("PATTERN", false),
        ("SECRETS", false),
        ("PASSWORDLESS", false),
        ("AUTHENTICATION", false),
    ];
    for (name, want) in cases {
        assert_eq!(is_secret_env_var(name), want, "name {name}");
    }
}

#[test]
fn every_token_shape_is_redacted_in_stderr() {
    let mut rows: Vec<(String, String, String)> = vec![
        (
            "ghp".into(),
            format!("ghp_{}", "Zq7".repeat(9)),
            "error *** done".into(),
        ),
        (
            "gho".into(),
            format!("gho_{}", "B4x".repeat(8)),
            "error *** done".into(),
        ),
        (
            "ghu".into(),
            format!("ghu_{}", "C5y".repeat(8)),
            "error *** done".into(),
        ),
        (
            "ghs".into(),
            format!("ghs_{}", "m5N".repeat(8)),
            "error *** done".into(),
        ),
        (
            "ghr".into(),
            format!("ghr_{}", "R6p".repeat(8)),
            "error *** done".into(),
        ),
        (
            "github_pat".into(),
            format!("github_pat_{}", "Ab1".repeat(8)),
            "error *** done".into(),
        ),
        (
            "AKIA".into(),
            format!("AKIA{}", "Z7".repeat(8)),
            "error *** done".into(),
        ),
        (
            "ASIA".into(),
            format!("ASIA{}", "Q4".repeat(8)),
            "error *** done".into(),
        ),
        (
            "AIza".into(),
            format!("AIza{}ab", "k_-".repeat(11)),
            "error *** done".into(),
        ),
        (
            "sk".into(),
            format!("sk-{}", "A1".repeat(10)),
            "error *** done".into(),
        ),
        (
            "Bearer".into(),
            format!("Bearer {}Z9", "t0k.".repeat(8)),
            "error Bearer *** done".into(),
        ),
        (
            "PEM".into(),
            format!(
                "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----",
                "MIIEowIBAAKCAQEA"
            ),
            "error *** done".into(),
        ),
        (
            "PGP".into(),
            format!(
                "-----BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: GnuPG\n\n{}\n-----END PGP PRIVATE KEY BLOCK-----",
                "MIIEowIBAAKCAQEA"
            ),
            "error *** done".into(),
        ),
    ];
    for letter in ['a', 'b', 'o', 'p', 'r', 's'] {
        rows.push((
            format!("xox{letter}"),
            format!("xox{letter}-{}", "1234-abcd".repeat(3)),
            "error *** done".into(),
        ));
    }
    let env = ActionEnv::default();
    for (name, token, want) in rows {
        let stderr = format!("error {token} done");
        let got = detail(&env, &stderr);
        assert_eq!(got, format!(": {want}"), "shape {name}");
        assert!(got.contains(REDACTED), "shape {name}");
        assert!(!got.contains(&token), "shape {name} leaked");
    }
}

#[test]
fn environment_secret_forms_are_redacted_through_stderr_detail() {
    let cases = [
        (
            "raw",
            "MY_SECRET",
            "abcdefghijkl",
            "error abcdefghijkl done",
        ),
        (
            "raw-unicode",
            "MY_SECRET",
            "café-secret-value",
            "error café-secret-value done",
        ),
        (
            "json-unicode",
            "MY_SECRET",
            "café-secret-value",
            "error caf\\u00e9-secret-value done",
        ),
        (
            "json-emoji",
            "MY_SECRET",
            "😀-secret-value",
            "error \\ud83d\\ude00-secret-value done",
        ),
        (
            "url-unicode",
            "MY_SECRET",
            "café-secret-value",
            "error caf%C3%A9-secret-value done",
        ),
        (
            "base64-unicode",
            "MY_SECRET",
            "café-secret-value",
            "error Y2Fmw6ktc2VjcmV0LXZhbHVl done",
        ),
        (
            "json-slash",
            "MY_SECRET",
            "secret/with/slash/value",
            "error secret\\/with\\/slash\\/value done",
        ),
        (
            "url-quote",
            "MY_SECRET",
            "secret value+/with",
            "error secret%20value%2B%2Fwith done",
        ),
        (
            "url-quote-plus",
            "MY_SECRET",
            "secret value+/with",
            "error secret+value%2B%2Fwith done",
        ),
        (
            "base64-offset-0",
            "MY_SECRET",
            "abcdefghijkl",
            "error YWJjZGVmZ2hpamts done",
        ),
        (
            "base64-offset-1",
            "MY_SECRET",
            "abcdefghijkl",
            "error FiY2RlZmdoaWprb done",
        ),
        (
            "base64-offset-2",
            "MY_SECRET",
            "abcdefghijkl",
            "error hYmNkZWZnaGlqa2 done",
        ),
        (
            "base64-crlf",
            "MY_SECRET",
            "abcdefgh\r\nxy",
            "error YWJjZGVmZ2gNCnh5 done",
        ),
        (
            "json-crlf",
            "MY_SECRET",
            "abcdefgh\r\nxy",
            "error abcdefgh\\r\\nxy done",
        ),
        (
            "raw-crlf",
            "MY_SECRET",
            "abcdefgh\r\nxy",
            "error abcdefgh\r\nxy done",
        ),
        (
            "newline-normalized",
            "MY_SECRET",
            "abcdefgh\r\nxy",
            "error abcdefgh\nxy done\n",
        ),
        (
            "line-form",
            "MULTI_SECRET",
            "line-one-secret\r\nline-two-secret",
            "error line-two-secret done",
        ),
        (
            "line-form-cr",
            "MULTI_SECRET",
            "line-one-secret\rline-two-secret",
            "error line-two-secret done",
        ),
    ];
    for (name, var, value, stderr) in cases {
        let env = env_with(var, value);
        assert_eq!(detail(&env, stderr), ": error *** done", "case {name}");
    }

    let env = env_with("MY_SECRET", "abcdefghijkl");
    assert_eq!(detail(&env, "error abcdefghijkl done"), ": error *** done");
    let not_secret = env_with("OTHER_VALUE", "abcdefghijkl");
    assert_eq!(
        detail(&not_secret, "error abcdefghijkl done"),
        ": error abcdefghijkl done"
    );
}

#[test]
fn github_tokens_are_hidden_after_any_character_in_stderr() {
    let env = ActionEnv::default();
    let token = format!("ghp_{}", "Zq7".repeat(9));
    let pat = format!("github_pat_{}", "Ab1".repeat(8));
    let cases = [
        ("letter", format!("x{token}"), ": x***".to_string()),
        ("word", format!("not{token}"), ": not***".to_string()),
        ("url-encoded", format!("%3D{token}"), ": %3D***".to_string()),
        (
            "ansi",
            format!("\u{1b}[32m{token}\u{1b}[0m"),
            ": \u{1b}[32m***\u{1b}[0m".to_string(),
        ),
        ("pat-letter", format!("x{pat}"), ": x***".to_string()),
    ];
    for (name, stderr, want) in cases {
        let got = detail(&env, &stderr);
        assert_eq!(got, want, "case {name}");
        assert!(got.contains(REDACTED), "case {name}");
        assert!(!got.contains("ghp_"), "case {name}: {got}");
        assert!(!got.contains("github_pat_"), "case {name}: {got}");
        assert!(!got.contains(&token), "case {name}: {got}");
        assert!(!got.contains(&pat), "case {name}: {got}");
    }
}

#[test]
fn redaction_happens_before_the_160_char_cut() {
    let secret = "secret-value-1234567890";
    let env = env_with("MY_SECRET", secret);
    let stderr = format!("{} {secret} (HTTP 403)", "x".repeat(140));
    let got = detail(&env, &stderr);
    assert!(got.contains(REDACTED));
    assert!(got.contains("HTTP 403"));
    assert!(!got.contains(secret));
    assert!(!got.contains("secret-value"));
    assert!(got.strip_prefix(": ").unwrap().chars().count() <= 160);

    let unicode_env = env_with("MY_SECRET", "café-secret-value");
    let stderr = format!("{} {} done", "x".repeat(145), "caf\\u00e9-secret-value");
    let got = detail(&unicode_env, &stderr);
    assert!(got.contains(REDACTED));
    assert!(!got.contains("caf\\u00e9"));
    assert!(got.strip_prefix(": ").unwrap().chars().count() <= 160);
}
