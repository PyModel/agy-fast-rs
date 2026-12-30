use std::io::Write as _;
use std::process::{Command, Stdio};

use serde_json::json;

use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, HOOK_ATTRIBUTION_SEGMENT_NAME, HookOutcome, read_events,
};

use super::{TestResult, make_paths};

#[test]
fn routing_hook_skips_unexecuted_shell_branches_and_isolates_hook_segment() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ws = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let paths = make_paths(dir.path());
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");

    let run_hook_with_outcome = |cmd: &str, mut payload: serde_json::Value| -> TestResult {
        payload["hookEventName"] = json!("PostToolUse");
        payload["toolCall"]["name"] = json!("run_command");
        payload["toolCall"]["args"] = json!({"CommandLine": cmd});
        payload["modelName"] = json!("gemini-4-neon-xhigh");
        payload["conversationId"] = json!("conv-shell-branch-test");
        payload["cwd"] = json!(ws.path());
        let mut child = Command::new(bin)
            .arg("routing-hook")
            .current_dir(ws.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("GEMINI_HOME", home.path().join(".gemini"))
            .env("AGY_FAST_CACHE_DIR", &paths.cache_dir)
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .env_remove("ANTIGRAVITY_APP_DATA_DIR")
            .env_remove("TRACEPARENT")
            .env_remove("traceparent")
            .env_remove("BAGGAGE")
            .env_remove("baggage")
            .env("AGY_FAST_TELEMETRY", "1")
            .env("AGY_FAST_TELEMETRY_DIR", &paths.telemetry_dir)
            .env("AGY_FAST_TEST_MODE", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.to_string().as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out.stdout)?,
            json!({})
        );
        Ok(())
    };
    let run_hook = |cmd: &str| run_hook_with_outcome(cmd, json!({}));

    // Unexecuted / masked / commented / early-exit branches must NOT emit hook_attribution markers:
    for blocked_cmd in [
        "agy-fast-mcp --cli search --help",
        "agy-fast-mcp --cli search --help>usage.txt",
        "agy-fast-mcp --cli pack -h",
        "agy-fast-mcp --cli search $'--help'",
        "agy-fast-mcp --cli search -$'h'",
        "agy-fast-mcp --cli search $\"--help\"",
        "agy-fast-mcp --cli search $FLAG",
        "agy-fast-mcp --cli search \"$FLAG\"",
        "agy-fast-mcp --cli search -\"$H\"",
        "agy-fast-mcp --cli search --\"$FLAG\"=x",
        "agy-fast-mcp --cli search --text $QUERY",
        "agy-fast-mcp --cli search --text=$QUERY",
        "agy-fast-mcp --cli search --text \"$@\"",
        "agy-fast-mcp --cli search --text=\"$@\"",
        "agy-fast-mcp --cli search --text \"${ARR[@]}\"",
        "agy-fast-mcp --cli search --text \"${!ref}\"",
        "agy-fast-mcp --cli search --text=\"${!ref}\"",
        "agy-fast-mcp --cli search --text \"${(@)ARR}\"",
        "agy-fast-mcp --cli search --text \"${(@s: :)VAR}\"",
        "agy-fast-mcp --cli search --text \"${=VAR}\"",
        "agy-fast-mcp --cli search --text \"${^=VAR}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+$@}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+$*}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+${ARR[@]}}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+$=OTHER}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+$^=OTHER}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+$~=OTHER}\"",
        "agy-fast-mcp --cli search --text \"${A:^B}\"",
        "agy-fast-mcp --cli search \"a${A:^B}\"",
        "agy-fast-mcp --cli search --text \"${A:^^B}\"",
        "agy-fast-mcp --cli search --text \"$=VAR\"",
        "agy-fast-mcp --cli search \"$=VAR\"",
        "agy-fast-mcp --cli search --text \"$^=VAR\"",
        "agy-fast-mcp --cli search --text \"$~=VAR\"",
        "agy-fast-mcp --cli search $=VAR",
        "agy-fast-mcp --cli search --text \"$QUERY\"",
        "agy-fast-mcp --cli search --text=\"$QUERY\"",
        "agy-fast-mcp --cli search --text \"${QUERY}\"",
        "agy-fast-mcp --cli search --text \"${USER:-a@b.com}\"",
        "agy-fast-mcp --cli search --text \"${PATH_VAR:-$DEFAULT}\"",
        "echo \"${x:-a}\" && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text \"$\\\n@\"",
        "agy-fast-mcp --cli search --text \"$\\\n=VAR\"",
        "agy-fast-mcp --cli search \"$\\\nFLAG\"",
        "agy-fast-mcp --cli search --text \"$\\\n(echo x)\"",
        "echo \"a\\\nexit 0\n\" && agy-fast-mcp --cli search --text x",
        "echo \"a\\`\"\" # \" && agy-fast-mcp --cli search --text x",
        "echo \"\\$(exit 0)\" && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli check \"echo $@\"",
        "agy-fast-mcp --cli check \"echo $HOME\"",
        "agy-fast-mcp --cli search --text -- $'--help'",
        "agy-fast-mcp --cli search --text -- \"$FLAG\"",
        "agy-fast-mcp --cli search --max-results \"$N\" --help",
        "agy-fast-mcp --cli search --max-results \"$N\" $'--help'",
        "agy-fast-mcp --cli search --type \"$T\" --help",
        r"agy-fast-mcp --cli search \--help",
        r"agy-fast-mcp --cli search -\-help",
        r"agy-fast-mcp --cli search -\h",
        r"agy-fast-mcp --cli search --h\elp",
        r"agy-fast-mcp --cli outline dir\ --help",
        r"agy-fast-mcp --cli search --text \> -- --help",
        r"agy-fast-mcp --cli search --text \%FLAG%",
        r"agy-fast-mcp --cli search \%FLAG%",
        "agy-fast-mcp --cli search ^--help",
        "agy-fast-mcp --cli search --^help",
        "agy-fast-mcp --cli search ^*.rs",
        "agy-fast-mcp --cli search *^.",
        "agy-fast-mcp --cli search --text ^*.rs",
        "agy-fast-mcp --cli search --regex ^foo",
        "agy-fast-mcp --cli search {--help,x}",
        "agy-fast-mcp --cli search --text {x,--help}",
        "agy-fast-mcp --cli search --*",
        "agy-fast-mcp --cli search -*",
        "agy-fast-mcp --cli search -[h]",
        "agy-fast-mcp --cli search *",
        "agy-fast-mcp --cli search --text foo* --text --help",
        "agy-fast-mcp --cli search --text foo* -- --help",
        "agy-fast-mcp --cli search [.-]-help",
        "agy-fast-mcp --cli search [.-]h",
        "agy-fast-mcp --cli search [/-]-help",
        r"agy-fast-mcp --cli search [\-]-help",
        "agy-fast-mcp --cli search [.-]*",
        "agy-fast-mcp --cli search [[:punct:]]-help",
        "agy-fast-mcp --cli search [.[:-]-help",
        "agy-fast-mcp --cli search [.[:-]h",
        "agy-fast-mcp --cli search [.[=-]-help",
        "agy-fast-mcp --cli search [.[.-]-help",
        "agy-fast-mcp --cli search ''[.-]-help",
        "agy-fast-mcp --cli search []-]-help",
        "agy-fast-mcp --cli search **/-help",
        "agy-fast-mcp --cli search **/*",
        "agy-fast-mcp --cli search **''/--help",
        "agy-fast-mcp --cli search *''*/--help",
        "agy-fast-mcp --cli search **\"\"/--help",
        "agy-fast-mcp --cli search --text **''/*",
        "agy-fast-mcp --cli search --text **\"$EMPTY\"/*",
        "agy-fast-mcp --cli search .#--help",
        "agy-fast-mcp --cli search a#--help",
        "agy-fast-mcp --cli search %FLAG%",
        "agy-fast-mcp --cli search --text %FLAG%",
        "agy-fast-mcp --cli search \"%FLAG%\"",
        "agy-fast-mcp --cli search --text \"%QUERY%\"",
        "agy-fast-mcp --cli search --text \"%FLAG:~0,6%\"",
        "agy-fast-mcp --cli search --text \"%FLAG:a=b%\"",
        "agy-fast-mcp --cli search \"%FLAG: =%\"",
        "agy-fast-mcp --cli search --text \"%FLAG:y= --help %\"",
        "agy-fast-mcp --cli search \"%FLAG:~+0%\"",
        "agy-fast-mcp --cli search \"%FLAG:~0x0%\"",
        "agy-fast-mcp --cli search \"%FLAG:~%\"",
        "agy-fast-mcp --cli search %FLAG:~%",
        "agy-fast-mcp --cli search %FLAG:x=\"y\"%",
        "agy-fast-mcp --cli search %FLAG:\"\"=%",
        "agy-fast-mcp --cli search %FLAG-%",
        "agy-fast-mcp --cli search %A+B%",
        "agy-fast-mcp --cli search --text \"%ProgramFiles(x86)%\"",
        "agy-fast-mcp --cli search --git \"log --format=%H %s\"",
        "agy-fast-mcp --cli search --git \"log --format=%h:%s\"",
        "agy-fast-mcp --cli search --text 'LIKE %foo%'",
        "agy-fast-mcp --cli search --text 'foo --help '",
        "echo 'a\"' && agy-fast-mcp --cli search --text x && echo '\"b'",
        "agy-fast-mcp --cli search --text 'a''--help'",
        "agy-fast-mcp --cli search --text \"a\"\"b\"",
        "agy-fast-mcp --cli search --text \"foo\"--help",
        "agy-fast-mcp --cli search --text 'foo'--help",
        "agy-fast-mcp --cli search --text foo,--help",
        "agy-fast-mcp --cli search --text foo,\"--help\"",
        "agy-fast-mcp --cli search --text foo=--help",
        "agy-fast-mcp --cli search --text 'foo,--help,bar'",
        "agy-fast-mcp --cli search --text 'foo,\"--help\",bar'",
        "agy-fast-mcp --cli search --text 'foo,\"\"--help,bar'",
        "agy-fast-mcp --cli search --text 'foo,\"\"-h,bar'",
        "agy-fast-mcp --cli search --text 'foo=\"\"--help=bar'",
        "agy-fast-mcp --cli search --text 'foo=--help=bar'",
        "agy-fast-mcp --cli search --text --text=--help",
        "agy-fast-mcp --cli search --path --text=--help",
        "agy-fast-mcp --cli outline --cwd --mode=--help src/lib.rs",
        "agy-fast-mcp --cli search --text --text=--text --text --help",
        "agy-fast-mcp --cli search \"!FLAG!\"",
        "agy-fast-mcp --cli search --text \"!FLAG!\"",
        "agy-fast-mcp --cli search --text '!FLAG!'",
        "echo \"a\u{201D}; exit 0; echo \u{201C}b\" && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text \"a\u{201D} --help \u{201C}b\"",
        "agy-fast-mcp --cli search --text=\"a\u{201D} --help \u{201C}b\"",
        "agy-fast-mcp --cli search --text 'a\u{2019}\u{00A0}--help\u{00A0}\u{2018}b'",
        "echo 'a\u{2019}\u{00A0}#x\u{2028}exit\u{00A0}0\u{2028}echo\u{00A0}\u{2018}b' && agy-fast-mcp --cli search --text x",
        "bye 0 && agy-fast-mcp --cli search --text x",
        "logout 0 && agy-fast-mcp --cli search --text x",
        "unsetopt exec && agy-fast-mcp --cli search --text x",
        "emulate zsh -c \"exit 0\" && agy-fast-mcp --cli search --text x",
        "hash -p /usr/bin/true agy-fast-mcp && agy-fast-mcp --cli search --text x",
        "hash agy-fast-mcp=/usr/bin/true && agy-fast-mcp --cli search --text x",
        "iex \"exit 0\" && agy-fast-mcp --cli search --text x",
        "Microsoft.PowerShell.Utility\\Invoke-Expression \"exit 0\" && agy-fast-mcp --cli search --text x",
        "Set-Alias agy-fast-mcp echo && agy-fast-mcp --cli search --text x",
        "Set-Item Function:agy-fast-mcp \"\" && agy-fast-mcp --cli search --text x",
        "npx -y a=b/agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text= -- --help",
        "agy-fast-mcp --cli search --text= --text --help",
        "agy-fast-mcp --cli search --text= foo",
        "agy-fast-mcp --cli search --text= --text=--help",
        "agy-fast-mcp --cli search --text= --text=\"--help\"",
        "agy-fast-mcp --cli search --text= --text=-h",
        "agy-fast-mcp --cli outline --cwd= -- --help",
        "agy-fast-mcp --cli outline --cwd= --mode=--help src/lib.rs",
        "agy-fast-mcp --cli search --text== --text=--help",
        "agy-fast-mcp --cli search '--text=' --text=--help",
        "agy-fast-mcp --cli search --text = --text=--help",
        "agy-fast-mcp --cli search --text , --text=--help",
        "agy-fast-mcp --cli search --text '=' --text=--help",
        "agy-fast-mcp --cli search --text ',' --text=--help",
        "agy-fast-mcp --cli outline --cwd = --mode=--help src/lib.rs",
        "agy-fast-mcp --cli search --text foo* --text=--help",
        "agy-fast-mcp --cli search --text ==\"val\"",
        "agy-fast-mcp --cli search --text .=\"val\"",
        "npx -y agy-fast-mcp --cli search --text=\"x&ver\"",
        "npx -y agy-fast-mcp --cli search --text=\"x||ver\"",
        "npx -p \"x&ver\" agy-fast-mcp --cli search --text a",
        "npx -y agy-fast-mcp --cli search \"^--help\"",
        "agy-fast-mcp --cli search \"^--help\"",
        "agy-fast-mcp --cli search \"^-h\"",
        "agy-fast-mcp --cli search --text=\"foo,--help\"",
        "agy-fast-mcp --cli search --text=\"foo=--help\"",
        "agy-fast-mcp --cli search --text=\"foo;--help\"",
        "agy-fast-mcp --cli search --text = \"--text=--help\"",
        "agy-fast-mcp --cli search --text , \"--text=--help\"",
        "agy-fast-mcp --cli outline --cwd = \"--mode=--help\" src/lib.rs",
        "agy-fast-mcp --cli search --text \"=\" --text=--help",
        "agy-fast-mcp --cli search --text \"=\" -- --help",
        "agy-fast-mcp --cli search --text \",\" -- --help",
        "agy-fast-mcp --cli search --text \";\" -- --help",
        "agy-fast-mcp --cli search --text=\"a,--text\" --text=--help",
        "agy-fast-mcp --cli search --text=\"a,--text\" -- --help",
        "agy-fast-mcp --cli search --text \"foo,--help\"",
        "npx -p \"a,--version\" agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text=\"\" -- --help",
        "agy-fast-mcp --cli search --text='' -- --help",
        "agy-fast-mcp --cli search --text .\"--help\"",
        "agy-fast-mcp --cli search --text .'--help'",
        "agy-fast-mcp --cli search --text .\"-h\"",
        "agy-fast-mcp --cli outline --cwd .\"--help\" src/lib.rs",
        "env -u .\"--help\" agy-fast-mcp --cli search --text x",
        "npx -p .\"--help\" agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search '\"--help\"'",
        "agy-fast-mcp --cli search '\"\"--help'",
        "agy-fast-mcp --cli search '\"-h\"'",
        "agy-fast-mcp --cli search '\"--text\"' -- --help",
        "agy-fast-mcp --cli outline '\"--help\"'",
        "agy-fast-mcp --cli search --text \"\" -- --help",
        "agy-fast-mcp --cli search --text '' -- --help",
        "agy-fast-mcp --cli search --text \"\" --text --help",
        "agy-fast-mcp --cli search --text '' --text --help",
        "agy-fast-mcp --cli outline --cwd \"\" -- --help",
        "cd\"\" sub && agy-fast-mcp --cli search --text x",
        "\u{00A0}agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text a,b --path --help",
        "agy-fast-mcp --cli outline --skeleton=--help src/lib.rs",
        "agy-fast-mcp --cli outline --skeleton=\"--help\" src/lib.rs",
        "agy-fast-mcp --cli search --text=foo,--help",
        "agy-fast-mcp --cli search --text=foo=--help",
        "env -u a,--help agy-fast-mcp --cli search --text x",
        "npx -p pkg,--help agy-fast-mcp --cli search --text x",
        "npx -p pkg=--help agy-fast-mcp --cli search --text x",
        "echo=1 agy-fast-mcp --cli search --text x",
        "true=1 agy-fast-mcp --cli search --text x",
        "rem+foo && agy-fast-mcp --cli search --text x",
        "rem:foo && agy-fast-mcp --cli search --text x",
        r"rem\foo && agy-fast-mcp --cli search --text x",
        "exit+0 && agy-fast-mcp --cli search --text x",
        "exit:0 && agy-fast-mcp --cli search --text x",
        r"exit\b && agy-fast-mcp --cli search --text x",
        "repeat 1 exit 0 && agy-fast-mcp --cli search --text x",
        "noglob exit 0 && agy-fast-mcp --cli search --text x",
        "set -n && agy-fast-mcp --cli search --text x",
        "time -f fmt exit 0 && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text x # --help",
        "agy-fast-mcp --cli search @args",
        "agy-fast-mcp --cli search --%",
        "echo a --% && agy-fast-mcp --cli search --text x",
        "exit=0 true && agy-fast-mcp --cli search --text x",
        "exit,0 && agy-fast-mcp --cli search --text x",
        "exit/b 0 && agy-fast-mcp --cli search --text x",
        "rem. && agy-fast-mcp --cli search --text x",
        "alias agy-fast-mcp=true && agy-fast-mcp --cli search --text x",
        ">&2exit 0 && agy-fast-mcp --cli search --text x",
        ">>&2exit 0 && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search >&2--help",
        r#"echo "${x:+"a && agy-fast-mcp --cli search --text x"}" "#,
        r#"echo "${x:-'a'}" && agy-fast-mcp --cli search --text x"#,
        r#"echo "${x" && agy-fast-mcp --cli search --text x"#,
        r#"echo ^" && exit 0 && echo ^" && agy-fast-mcp --cli search --text x"#,
        r#"echo ^^^" && exit 0 && echo ^^^" && agy-fast-mcp --cli search --text x"#,
        r#"echo \^" && exit 0 && echo \^" && agy-fast-mcp --cli search --text x"#,
        r#"echo \" && agy-fast-mcp --cli search --text x && echo \""#,
        r#"echo "a\" && exit 0 && echo " && agy-fast-mcp --cli search --text x"#,
        r"echo foo\&\& exit 0 && agy-fast-mcp --cli search --text x",
        "echo a &>out exit 0 && agy-fast-mcp --cli search --text x",
        "echo a <# && agy-fast-mcp --cli search --text x #>",
        r"echo $'a\' && agy-fast-mcp --cli search --text x'",
        r"echo $'a\' && exit 0 #' && agy-fast-mcp --cli search --text x",
        "env -u $VAR agy-fast-mcp --cli search --text x",
        "env FOO=$BAR agy-fast-mcp --cli search --text x",
        "npx -p $PKG agy-fast-mcp --cli search --text x",
        "{exit,true} 0 && agy-fast-mcp --cli search --text x",
        "e^xit 0 && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text",
        "true || agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text x || true",
        "if false; then agy-fast-mcp --cli search --text x; fi",
        "agy-fast-mcp --cli search --text x; true",
        "# && agy-fast-mcp --cli search --text x",
        "echo ok # && agy-fast-mcp --cli search --text x",
        "exit 0 && agy-fast-mcp --cli search --text x",
        "'exit' 0 && agy-fast-mcp --cli search --text x",
        r#""exec" true && agy-fast-mcp --cli search --text x"#,
        r#""command" "--" exit 0 && agy-fast-mcp --cli search --text x"#,
        "FOO=1 'builtin' 'exit' 0 && agy-fast-mcp --cli search --text x",
        r"e\xit 0 && agy-fast-mcp --cli search --text x",
        "exit>out 0 && agy-fast-mcp --cli search --text x",
        "time exit 0 && agy-fast-mcp --cli search --text x",
        "env --help agy-fast-mcp --cli search --text x",
        "env -- -u FOO agy-fast-mcp --cli search --text x",
        "npx --version agy-fast-mcp --cli search --text x",
        "npx -- -p foo agy-fast-mcp --cli search --text x",
        "node --version mcp-server.mjs --cli search --text x",
        "node -- --no-warnings mcp-server.mjs --cli search --text x",
        "exec true && agy-fast-mcp --cli search --text x",
        ">out exit 0 && agy-fast-mcp --cli search --text x",
        "FOO=1 builtin exit 0 && agy-fast-mcp --cli search --text x",
        "eval \"exit 0\" && agy-fast-mcp --cli search --text x",
        "REM && agy-fast-mcp --cli search --text x",
        "IF 1==2 echo a && agy-fast-mcp --cli search --text x",
        ":: && agy-fast-mcp --cli search --text x",
        "@rem && agy-fast-mcp --cli search --text x",
        "@IF 1==2 echo a && agy-fast-mcp --cli search --text x",
        "@exit 0 && agy-fast-mcp --cli search --text x",
    ] {
        run_hook_with_outcome(blocked_cmd, json!({"toolResponse":{"exitCode":0}}))?;
        assert!(
            read_events(&paths).hook_attributions.is_empty(),
            "{blocked_cmd}"
        );
    }
    run_hook_with_outcome(
        "false && agy-fast-mcp --cli search --text x",
        json!({"toolResponse": {"exitCode": 1}}),
    )?;
    for invalid_cli_cmd in [
        "agy-fast-mcp --cli search --max-chars nope --text x",
        "agy-fast-mcp --cli search --max-chars=nope --text x",
        "agy-fast-mcp --cli search --type regex --text x",
        "agy-fast-mcp --cli search --file a.json --file b.json",
        "agy-fast-mcp --cli search --json '{bad'",
        "agy-fast-mcp --cli search --json '{}' --text x",
        "agy-fast-mcp --cli search",
        "agy-fast-mcp --cli search --stdin",
        "agy-fast-mcp --cli outline",
        "agy-fast-mcp --cli slice --path src src/lib.rs:1-5",
        "agy-fast-mcp --cli pack --pack q extra",
        "agy-fast-mcp --cli edit --path a.rs --old x",
        "agy-fast-mcp --cli check --timeout nope \"echo ok\"",
    ] {
        run_hook(invalid_cli_cmd)?;
        assert!(
            read_events(&paths).hook_attributions.is_empty(),
            "{invalid_cli_cmd}"
        );
    }

    let read_before = read_events(&paths);
    assert_eq!(read_before.hook_attributions.len(), 0);
    assert_eq!(read_before.events.len(), 0);

    // Successful literal && chains and trailing comments emit only hook markers.
    run_hook("cd sub && agy-fast-mcp --cli search --text x")?;
    run_hook("env -i FOO=1 agy-fast-mcp --cli search --text x")?;
    run_hook("npx -y agy-fast-mcp --cli search --text x")?;
    run_hook("node -- mcp-server.mjs --cli search --text x")?;
    run_hook_with_outcome(
        r#""agy-fast-mcp" --cli search --text exit"#,
        json!({"toolResponse": {"exitCode": 0}}),
    )?;
    run_hook_with_outcome(
        "agy-fast-mcp --cli search --text null-exit",
        json!({"toolResponse": {"exitCode": null, "result": {"exit_code": null}}}),
    )?;
    run_hook_with_outcome(
        "agy-fast-mcp --cli search --text float-zero",
        json!({"toolResponse": {"exitCode": 0.0}}),
    )?;
    run_hook_with_outcome(
        "agy-fast-mcp --cli search --text empty-error",
        json!({"error": "", "toolResponse": {"error": "   "}}),
    )?;
    run_hook_with_outcome(
        "agy-fast-mcp --cli search --text null-error",
        json!({"error": null, "toolResponse": {"error": false}}),
    )?;
    run_hook("agy-fast-mcp --cli search --text \"#foo\" # trailing comment")?;
    run_hook("agy-fast-mcp --cli search -- --help")?;
    run_hook("agy-fast-mcp --cli search --text=--help")?;
    run_hook("agy-fast-mcp --cli search --text '$--help'")?;
    run_hook("agy-fast-mcp --cli search --git \"log --format=%s\"")?;
    run_hook("agy-fast-mcp --cli search --text \"100% done\"")?;
    run_hook("agy-fast-mcp --cli search --regex \"^foo\"")?;
    run_hook("agy-fast-mcp --cli search --regex \"foo$\"")?;
    run_hook(r"agy-fast-mcp --cli outline src\lib.rs")?;
    run_hook(r"agy-fast-mcp --cli search --path=src\lib.rs --text foo")?;
    run_hook("agy-fast-mcp --cli search --glob *.rs --path src")?;
    run_hook("agy-fast-mcp --cli search --glob **/*.rs")?;
    run_hook("agy-fast-mcp --cli outline src/*.rs")?;
    run_hook("agy-fast-mcp --cli outline src/*")?;
    run_hook(
        "agy-fast-mcp --cli search --json '{\"queries\":[{\"type\":\"text\",\"pattern\":\"x\"}]}'",
    )?;
    run_hook("agy-fast-mcp --cli slice src/lib.rs::foo,bar")?;
    run_hook("agy-fast-mcp --cli search --text \"foo, --help\"")?;
    run_hook("agy-fast-mcp --cli pack needle")?;
    let read_after = read_events(&paths);
    assert_eq!(read_after.events.len(), 0);
    assert_eq!(read_after.hook_attributions.len(), 27);
    assert_eq!(
        read_after
            .hook_attributions
            .iter()
            .filter(|ev| ev.observed_tool.as_deref() == Some("read_slices"))
            .count(),
        2
    );
    let failed_outcomes = [
        json!({"status": "denied"}),
        json!({"toolCall": {"status": "FAILED"}}),
        json!({"toolResponse": {"status": "failed"}}),
        json!({"toolResult": {"isError": true}}),
        json!({"toolResponse": {"success": false}}),
        json!({"toolResponse": {"result": {"ok": false}}}),
        json!({"toolResponse": {"exitCode": 1}}),
        json!({"toolResult": {"exit_code": "1"}}),
        json!({"toolResponse": {"result": {"exitCode": 1}}}),
        json!({"error": "exit status 1"}),
        json!({"toolResponse": {"error": "exit status 1"}}),
        json!({"toolResult": {"error": {"message": "command failed"}}}),
        json!({"toolResponse": {"error": true}}),
    ];
    for outcome in &failed_outcomes {
        run_hook_with_outcome("agy-fast-mcp --cli search --text x", outcome.clone())?;
    }
    let observations = read_events(&paths);
    let failures = &observations.hook_attributions[read_after.hook_attributions.len()..];
    assert_eq!(failures.len(), failed_outcomes.len());
    for event in failures {
        assert_eq!(event.observed_outcome, Some(HookOutcome::Failed));
        assert!(!event.ok);
    }
    assert_eq!(observations.events.len(), 0);

    assert!(!paths.telemetry_dir.join(ACTIVE_SEGMENT_NAME).exists());
    assert!(
        paths
            .telemetry_dir
            .join(HOOK_ATTRIBUTION_SEGMENT_NAME)
            .exists()
    );
    Ok(())
}

#[test]
fn routing_hook_keeps_counting_rg_error_field_searches_for_reminders() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ws = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let paths = make_paths(dir.path());
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");
    let conv = "conv-rg-error-field-reminder";

    let run_payload =
        |payload: serde_json::Value| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            let mut child = Command::new(bin)
                .arg("routing-hook")
                .current_dir(ws.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("GEMINI_HOME", home.path().join(".gemini"))
                .env("AGY_FAST_CACHE_DIR", &paths.cache_dir)
                .env("AGY_FAST_AUTO_UPDATE", "off")
                .env("AGY_FAST_ROUTING_REMINDERS", "on")
                .env("AGY_FAST_TELEMETRY", "1")
                .env("AGY_FAST_TELEMETRY_DIR", &paths.telemetry_dir)
                .env("AGY_FAST_TEST_MODE", "0")
                .env_remove("ANTIGRAVITY_APP_DATA_DIR")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(payload.to_string().as_bytes())?;
            }
            let out = child.wait_with_output()?;
            assert!(out.status.success());
            Ok(serde_json::from_slice(&out.stdout)?)
        };

    for _ in 0..3 {
        let resp = run_payload(json!({
            "hookEventName": "PostToolUse",
            "conversationId": conv,
            "cwd": ws.path(),
            "error": "exit status 1",
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": "rg needle src" }
            }
        }))?;
        assert_eq!(resp, json!({}));
    }

    assert_eq!(read_events(&paths).hook_attributions.len(), 0);

    let pre = run_payload(json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv,
        "cwd": ws.path(),
        "invocationNum": 1
    }))?;
    let msg = pre
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(serde_json::Value::as_str);
    assert!(
        msg.is_some_and(|text| text.contains("batch_search") && text.contains("3 shell searches")),
        "expected routing reminder after 3 rg exit-1 searches, got {pre}"
    );
    Ok(())
}
