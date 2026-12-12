use std::error::Error;
use std::path::Path;
use std::time::Duration;

use rushy_core::{Flow, JobState, Shell, ShellState};

type TestResult = Result<(), Box<dyn Error>>;

fn shell(dir: &Path) -> Shell {
    Shell::new(ShellState::new(dir.to_path_buf(), std::env::vars()))
}

async fn read(dir: &Path, name: &str) -> std::io::Result<String> {
    tokio::fs::read_to_string(dir.join(name)).await
}

#[tokio::test]
async fn redirection_writes_appends_and_reads() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("echo hello > out.txt").await?;
    sh.run_line("echo world >> out.txt").await?;
    assert_eq!(read(dir.path(), "out.txt").await?, "hello\nworld\n");
    sh.run_line("wc -l < out.txt > count.txt").await?;
    assert_eq!(read(dir.path(), "count.txt").await?.trim(), "2");
    Ok(())
}

#[tokio::test]
async fn multi_stage_pipeline() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("printf 'a\\nb\\nc\\n' | grep -v b | wc -l > n.txt")
        .await?;
    assert_eq!(read(dir.path(), "n.txt").await?.trim(), "2");
    Ok(())
}

#[tokio::test]
async fn exit_status_propagates() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("false").await?;
    assert_eq!(sh.last_status(), 1);
    sh.run_line("true").await?;
    assert_eq!(sh.last_status(), 0);
    sh.run_line("rushy-definitely-missing-command").await?;
    assert_eq!(sh.last_status(), 127);
    sh.run_line("false; echo $? > s.txt").await?;
    assert_eq!(read(dir.path(), "s.txt").await?, "1\n");
    assert_eq!(sh.run_line("exit 7").await?, Flow::Exit(7));
    Ok(())
}

#[tokio::test]
async fn ctrl_z_stops_the_foreground_command_and_fg_resumes_it() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let fg = sh.state().foreground();
    // Stand in for the terminal: stop the process, then report Ctrl-Z.
    let stopper = tokio::spawn(async move {
        for _ in 0..300 {
            if let Some(pid) = fg.pids().first().copied() {
                let _ = std::process::Command::new("kill")
                    .args(["-TSTP", &pid.to_string()])
                    .status();
                fg.request_stop();
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    });
    sh.run_line("sleep 1 2> /dev/null").await?;
    assert!(stopper.await?, "the command never started");
    assert_eq!(sh.last_status(), 146);
    assert_eq!(sh.job_count(), 1);
    sh.run_line("jobs > j.txt").await?;
    assert!(read(dir.path(), "j.txt").await?.contains("Stopped"));
    sh.run_line("fg > /dev/null").await?;
    assert_eq!(sh.last_status(), 0);
    assert_eq!(sh.job_count(), 0);
    Ok(())
}

#[tokio::test]
async fn only_exported_variables_reach_children() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let script = "secret=s1; sh -c 'echo [$secret]'; \
        export secret; sh -c 'echo [$secret]'; \
        export -n secret; sh -c 'echo [$secret]'; echo $secret; \
        export NEW=n; sh -c 'echo [$NEW]'; \
        unset NEW; NEW=again; sh -c 'echo [$NEW]'";
    sh.run_line(&format!("{{ {script}; }} > e.txt")).await?;
    assert_eq!(
        read(dir.path(), "e.txt").await?,
        "[]\n[s1]\n[]\ns1\n[n]\n[]\n"
    );
    assert!(sh.state().is_exported("PWD"));
    Ok(())
}

#[tokio::test]
async fn variables_expand_with_quoting_rules() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("export GREETING='hi there'").await?;
    sh.run_line(r#"echo "$GREETING" ${GREETING} '$GREETING' > v.txt"#)
        .await?;
    assert_eq!(
        read(dir.path(), "v.txt").await?,
        "hi there hi there $GREETING\n"
    );
    sh.run_line("FOO=bar sh -c 'echo $FOO' > f.txt").await?;
    assert_eq!(read(dir.path(), "f.txt").await?, "bar\n");
    assert_eq!(sh.state().var("FOO"), None);
    sh.run_line("unset GREETING").await?;
    assert_eq!(sh.state().var("GREETING"), None);
    Ok(())
}

#[tokio::test]
async fn aliases_and_cd() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = tokio::fs::canonicalize(dir.path()).await?;
    tokio::fs::create_dir(root.join("sub")).await?;
    let mut sh = shell(&root);
    sh.run_line("alias greet='echo hi'").await?;
    sh.run_line("greet > a.txt").await?;
    assert_eq!(read(&root, "a.txt").await?, "hi\n");
    sh.run_line("cd sub").await?;
    assert_eq!(sh.state().cwd(), root.join("sub"));
    sh.run_line("pwd > p.txt").await?;
    assert_eq!(
        read(&root.join("sub"), "p.txt").await?.trim(),
        root.join("sub").display().to_string()
    );
    sh.run_line("cd ..").await?;
    assert_eq!(sh.state().cwd(), root);
    sh.run_line("cd missing-dir").await?;
    assert_eq!(sh.last_status(), 1);
    Ok(())
}

#[tokio::test]
async fn builtin_output_feeds_pipeline() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("alias ll='ls -l'; alias gs='git status'")
        .await?;
    sh.run_line("alias | wc -l > n.txt").await?;
    assert_eq!(read(dir.path(), "n.txt").await?.trim(), "2");
    Ok(())
}

#[tokio::test]
async fn history_dedupes_consecutive_and_skips_leading_space() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("true").await?;
    sh.run_line("true").await?;
    sh.run_line(" false").await?;
    sh.run_line("pwd").await?;
    assert_eq!(sh.state().history(), ["true", "pwd"]);
    Ok(())
}

#[tokio::test]
async fn failed_command_stderr_is_captured_for_ai_fix() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.state_mut().set_capture_stderr(true);
    sh.run_line("sh -c 'echo boom >&2; exit 3'").await?;
    let f = sh.last_failure().ok_or("no failure recorded")?;
    assert_eq!((f.exit_code, f.stderr.trim()), (3, "boom"));
    assert_eq!(f.command, "sh -c 'echo boom >&2; exit 3'");
    sh.record_external("ai explain x", 0, "");
    assert!(
        sh.last_failure().is_some(),
        "a successful ai command keeps the failure"
    );
    sh.run_line("true").await?;
    assert!(sh.last_failure().is_none());
    sh.run_line("rushy-definitely-missing-command").await?;
    let f = sh.last_failure().ok_or("no failure recorded")?;
    assert_eq!(f.exit_code, 127);
    assert!(f.stderr.contains("command not found"));
    Ok(())
}

#[tokio::test]
async fn captured_stderr_is_still_a_terminal() -> TestResult {
    use std::io::IsTerminal as _;
    if !std::io::stderr().is_terminal() {
        println!("skipped: standard error is not a terminal");
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.state_mut().set_capture_stderr(true);
    sh.run_line("sh -c '[ -t 2 ] && echo tty > t.txt; echo boom >&2; exit 3'")
        .await?;
    assert_eq!(read(dir.path(), "t.txt").await?, "tty\n");
    let f = sh.last_failure().ok_or("no failure recorded")?;
    assert_eq!((f.exit_code, f.stderr.as_str()), (3, "boom\n"));
    Ok(())
}

#[tokio::test]
async fn a_helper_left_running_does_not_hold_the_prompt() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.state_mut().set_capture_stderr(true);
    let start = std::time::Instant::now();
    // The background `sleep` keeps the captured standard error open.
    sh.run_line("sh -c 'sleep 5 > /dev/null &'").await?;
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(sh.last_status(), 0);
    Ok(())
}

#[tokio::test]
async fn log_collects_stdout_and_stderr_of_every_command() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.state_mut().set_log(true);
    sh.run_line("echo first; sh -c 'echo oops >&2; exit 4'; pwd; echo a | wc -c")
        .await?;
    let (out, err) = sh.state_mut().take_log();
    assert!(out.contains("first\n"), "{out}");
    assert!(
        out.contains(&dir.path().display().to_string()),
        "builtin output is logged: {out}"
    );
    assert!(
        out.trim_end().ends_with('2'),
        "last stage output is logged: {out}"
    );
    assert_eq!(err.trim(), "oops");
    sh.state_mut().set_log(false);
    sh.run_line("echo quiet").await?;
    assert_eq!(sh.state_mut().take_log(), (String::new(), String::new()));
    Ok(())
}

#[tokio::test]
async fn sigterm_is_forwarded_to_the_foreground_command() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let fg = sh.state().foreground();
    let task = tokio::spawn(async move {
        let ok = sh.run_line("sleep 30").await.is_ok();
        (ok, sh.last_status())
    });
    for _ in 0..300 {
        if !fg.pids().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(fg.signal("TERM"), 1);
    let (ok, status) = tokio::time::timeout(Duration::from_secs(10), task).await??;
    assert!(ok);
    assert_eq!(status, 143, "128 + SIGTERM");
    assert!(fg.pids().is_empty());
    Ok(())
}

/// Runs `script` with stdout to `out.txt` and returns that file.
async fn out(sh: &mut Shell, dir: &Path, script: &str) -> Result<String, Box<dyn Error>> {
    sh.run_line(&format!("{{ {script}\n}} > out.txt")).await?;
    Ok(read(dir, "out.txt").await?)
}

#[tokio::test]
async fn and_or_negation_and_errexit() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let o = out(
        &mut sh,
        dir.path(),
        "true && echo a; false && echo b; false || echo c; ! false && echo d",
    )
    .await?;
    assert_eq!(o, "a\nc\nd\n");
    sh.run_line("! true").await?;
    assert_eq!(sh.last_status(), 1);
    sh.run_line("set -e").await?;
    assert_eq!(
        sh.run_line("false || true; echo still").await?,
        Flow::Continue
    );
    assert_eq!(sh.run_line("false; echo never").await?, Flow::Exit(1));
    Ok(())
}

#[tokio::test]
async fn compound_commands_and_loops() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let script = r#"
if [ 1 -eq 2 ]; then echo no; elif test a = a; then echo elif; else echo else; fi
for i in 1 2 3; do [ $i = 2 ] && continue; echo f$i; done
i=0; while [ $i -lt 5 ]; do i=$((i+1)); [ $i = 4 ] && break; done; echo w$i
until true; do echo never; done
for ((j=0; j<3; j++)); do printf %s $j; done; echo
case foo.rs in *.txt) echo txt;; *.rs|*.go) echo code;& x) echo fell;; *) echo other;; esac
(( 3 > 2 )) && echo arith
[[ abc == a* && -n abc ]] && echo cond
[[ "a*" == "a*" ]] && echo literal
[[ abc =~ ^a.c$ ]] && echo regex
"#;
    let o = out(&mut sh, dir.path(), script).await?;
    assert_eq!(
        o,
        "elif\nf1\nf3\nw4\n012\ncode\nfell\narith\ncond\nliteral\nregex\n"
    );
    Ok(())
}

#[tokio::test]
async fn functions_locals_return_and_positionals() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let script = r#"
greet() { local who=${1:-world}; echo "hi $who ($#)"; return 3; }
greet; echo $?; greet bob x
who=outer; greet z >/dev/null; echo $who
set -- a "b c" d
for a in "$@"; do echo "<$a>"; done
echo $# $1
shift; echo "$*"
fact() { if [ $1 -le 1 ]; then echo 1; else echo $(( $1 * $(fact $(( $1 - 1 ))) )); fi; }
fact 5
"#;
    let o = out(&mut sh, dir.path(), script).await?;
    assert_eq!(
        o,
        "hi world (0)\n3\nhi bob (2)\nouter\n<a>\n<b c>\n<d>\n3 a\nb c d\n120\n"
    );
    assert_eq!(sh.function_names(), ["fact", "greet"]);
    Ok(())
}

#[tokio::test]
async fn expansions() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = tokio::fs::canonicalize(dir.path()).await?;
    for f in ["a.rs", "b.rs", "c.txt"] {
        tokio::fs::write(root.join(f), "").await?;
    }
    let mut sh = shell(&root);
    let script = r#"
echo $(echo inner) `echo back` $((2 ** 10))
v=path/to/file.tar.gz
echo ${v##*/} ${v%%.*} ${v#*/} ${v%.*} ${#v}
echo ${unset:-dflt} ${v:+set} ${v/file/FILE} ${v//t/T} ${v:5:2} ${v^^}
echo ${new:=assigned} $new
echo {a,b}{1,2} x{1..3} {01..03} {c..a}
echo *.rs; echo '*.rs' "*.rs" nomatch*
w="one   two"; printf '[%s]' $w "$w"; echo
x=; printf '[%s]' "$x" $x; echo
IFS=: ; y=a:b; printf '[%s]' $y; echo; unset IFS
echo $'tab\there'
echo ~ | grep -q / && echo tilde
"#;
    let o = out(&mut sh, &root, script).await?;
    let want = "inner back 1024\n\
file.tar.gz path/to/file to/file.tar.gz path/to/file.tar 19\n\
dflt set path/to/FILE.tar.gz paTh/To/file.Tar.gz to PATH/TO/FILE.TAR.GZ\n\
assigned assigned\n\
a1 a2 b1 b2 x1 x2 x3 01 02 03 c b a\n\
a.rs b.rs\n*.rs *.rs nomatch*\n\
[one][two][one   two]\n\
[]\n\
[a][b]\n\
tab\there\n\
tilde\n";
    assert_eq!(o, want);
    sh.run_line("echo ${missing:?is required}").await?;
    assert_eq!(sh.last_status(), 1);
    sh.run_line("set -u; echo $missing; echo never > never.txt")
        .await?;
    assert!(read(&root, "never.txt").await.is_err());
    Ok(())
}

#[tokio::test]
async fn redirections_heredocs_and_process_substitution() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("sh -c 'echo out; echo err >&2' > both.txt 2>&1")
        .await?;
    assert_eq!(read(dir.path(), "both.txt").await?, "out\nerr\n");
    sh.run_line("sh -c 'echo e >&2' 2> err.txt").await?;
    assert_eq!(read(dir.path(), "err.txt").await?, "e\n");
    sh.run_line("sh -c 'echo o; echo e >&2' &> all.txt").await?;
    assert_eq!(read(dir.path(), "all.txt").await?, "o\ne\n");
    sh.run_line("echo x >&2 2>/dev/null").await?;
    sh.run_line("name=World\ncat <<EOF > h.txt\nHello $name\n$(echo sub)\nEOF")
        .await?;
    assert_eq!(read(dir.path(), "h.txt").await?, "Hello World\nsub\n");
    sh.run_line("cat <<'EOF' > q.txt\n$name\nEOF").await?;
    assert_eq!(read(dir.path(), "q.txt").await?, "$name\n");
    sh.run_line("tr a-z A-Z <<< hello > s.txt").await?;
    assert_eq!(read(dir.path(), "s.txt").await?, "HELLO\n");
    sh.run_line("cat <(echo one) <(echo two) > p.txt").await?;
    assert_eq!(read(dir.path(), "p.txt").await?, "one\ntwo\n");
    sh.run_line("set -C; echo new > s.txt").await?;
    assert_eq!(sh.last_status(), 1);
    sh.run_line("echo forced >| s.txt; set +C").await?;
    assert_eq!(read(dir.path(), "s.txt").await?, "forced\n");
    sh.run_line("sh -c 'echo piped >&2' 2>&1 | tr a-z A-Z > up.txt")
        .await?;
    assert_eq!(read(dir.path(), "up.txt").await?, "PIPED\n");
    Ok(())
}

#[tokio::test]
async fn pipelines_with_compound_stages_and_read() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let script = r#"
printf 'a b\nc d\n' | while read x y; do echo "$y-$x"; done
for i in 3 1 2; do echo $i; done | sort | tr '\n' ' '; echo
echo "k=v" | { IFS== read k v; echo "$k:$v"; }
read -r line <<< 'back\slash'; echo "$line"
false | true; echo $?
set -o pipefail; false | true; echo $?; set +o pipefail
"#;
    let o = out(&mut sh, dir.path(), script).await?;
    assert_eq!(o, "b-a\nd-c\n1 2 3 \nk:v\nback\\slash\n0\n1\n");
    Ok(())
}

#[tokio::test]
async fn builtins_work() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = tokio::fs::canonicalize(dir.path()).await?;
    tokio::fs::create_dir_all(root.join("sub/deep")).await?;
    tokio::fs::write(
        root.join("lib.sh"),
        "alias hey='echo hey'\nhey from-source\nlibvar=$1\nreturn 4\necho never\n",
    )
    .await?;
    let mut sh = shell(&root);
    let script = r#"
. ./lib.sh arg; echo "$? $libvar"
eval 'echo ev; echo $((1+1))'
type cd | head -c 5; echo
command -v true
builtin echo bi
printf '%05.1f|%-3s|%x\n' 3.14159 ab 255
echo -e 'a\tb'
test -d sub && [ -f lib.sh ] && echo tests
f() { echo func; }; command f 2>/dev/null || echo nocmd
unset -f f; type f >/dev/null 2>&1 || echo gone
trap 'echo trapped' EXIT; trap | grep -c EXIT
"#;
    let o = out(&mut sh, &root, script).await?;
    assert_eq!(
        o,
        "hey from-source\n4 arg\nev\n2\ncd is\ntrue\nbi\n003.1|ab |ff\na\tb\ntests\nnocmd\ngone\n1\n"
    );
    sh.run_line("pushd sub > /dev/null; pushd deep > /dev/null")
        .await?;
    assert_eq!(sh.state().cwd(), root.join("sub/deep"));
    sh.run_line("popd > /dev/null").await?;
    assert_eq!(sh.state().cwd(), root.join("sub"));
    sh.run_line("cd ..").await?;
    sh.state_mut()
        .set_cdpath(vec![root.join("sub").display().to_string()]);
    sh.run_line("cd deep > /dev/null").await?;
    assert_eq!(sh.state().cwd(), root.join("sub/deep"));
    sh.run_line(&format!("cd {}", root.display())).await?;
    sh.state_mut().set_auto_cd(true);
    sh.run_line("sub").await?;
    assert_eq!(sh.state().cwd(), root.join("sub"));
    assert_eq!(sh.run_line("exit 5").await?, Flow::Exit(5));
    Ok(())
}

#[tokio::test]
async fn exit_trap_runs_on_exit() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("trap 'echo bye > bye.txt' EXIT").await?;
    assert_eq!(sh.run_line("exit 2").await?, Flow::Exit(2));
    assert_eq!(read(dir.path(), "bye.txt").await?, "bye\n");
    Ok(())
}

#[tokio::test]
async fn options_and_positional_api() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    assert!(sh.state_mut().set_option("xtrace", true));
    assert!(!sh.state_mut().set_option("bogus", true));
    sh.state_mut().set_option("xtrace", false);
    sh.state_mut()
        .set_positional("script.xsh".into(), vec!["a".into(), "b".into()]);
    let o = out(&mut sh, dir.path(), "echo $0 $# $2").await?;
    assert_eq!(o, "script.xsh 2 b\n");
    sh.state_mut().set_option("noexec", true);
    sh.run_line("echo hi > noexec.txt").await?;
    assert!(read(dir.path(), "noexec.txt").await.is_err());
    Ok(())
}

#[tokio::test]
async fn background_compound_job_runs_as_task() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("{ echo bg > bg.txt; exit 6; } &").await?;
    sh.run_line("wait").await?;
    assert_eq!(read(dir.path(), "bg.txt").await?, "bg\n");
    sh.run_line("sleep 5 & kill %1").await?;
    assert_eq!(sh.job_count(), 1);
    sh.run_line("wait").await?;
    assert_eq!(sh.job_count(), 0);
    Ok(())
}

#[tokio::test]
async fn background_jobs_are_reaped() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("sh -c 'exit 3' &").await?;
    for _ in 0..200 {
        let done = sh.reap_jobs();
        if let Some(job) = done.first() {
            assert_eq!(job.state, JobState::Done(3));
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Err("background job never finished".into())
}

#[tokio::test]
async fn getopts_parses_options_like_posix() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let script = r#"
while getopts "ab:c" o -acb val -c -- -a; do echo "$o=${OPTARG-}"; done; echo "ind=$OPTIND"
OPTIND=1
while getopts "ab:" o -bval -x 2>/dev/null; do echo "$o=${OPTARG-unset}"; done; echo "ind=$OPTIND"
OPTIND=1
while getopts ":ab:" o -x -b; do echo "$o=${OPTARG-unset}"; done; echo "ind=$OPTIND"
f() { local OPTIND; while getopts v o "$@"; do echo "f:$o"; done; shift $((OPTIND-1)); echo "rest=$*"; }
f -v -v x y; f -v z
OPTIND=1; getopts a o x; echo "$? $o $OPTIND"
OPTIND=1; getopts é: o -éarg; echo "$o $OPTARG"
getopts; echo "usage $?"
"#;
    let o = out(&mut sh, dir.path(), script).await?;
    assert_eq!(
        o,
        "a=\nc=\nb=val\nc=\nind=5\n\
         b=val\n?=unset\nind=3\n\
         ?=x\n:=b\nind=3\n\
         f:v\nf:v\nrest=x y\nf:v\nrest=z\n\
         1 ? 1\n\
         é arg\n\
         usage 2\n"
    );
    Ok(())
}

#[tokio::test]
async fn local_without_value_starts_unset_and_restores_exports() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let script = r#"
x=5; export XSH_T=outer
f() { local x XSH_T; echo "[${x-unset}][${XSH_T-unset}]"; x=6; XSH_T=inner; }
f; echo "$x"; sh -c 'echo "child=$XSH_T"'
"#;
    let o = out(&mut sh, dir.path(), script).await?;
    assert_eq!(o, "[unset][unset]\n5\nchild=outer\n");
    Ok(())
}

#[tokio::test]
async fn cd_is_logical_by_default_and_physical_with_p() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = tokio::fs::canonicalize(dir.path()).await?;
    tokio::fs::create_dir_all(root.join("real/sub")).await?;
    tokio::fs::symlink(root.join("real/sub"), root.join("link")).await?;
    let mut sh = shell(&root);
    let r = root.display();
    let o = out(
        &mut sh,
        &root,
        &format!(
            "cd {r}/link; pwd; pwd -P; cd ..; pwd; cd ./link/../link/.; pwd; cd -P link 2>/dev/null || cd -P {r}/link; pwd; cd -L -P {r}/link; pwd; cd /; cd ..; pwd"
        ),
    )
    .await?;
    assert_eq!(
        o,
        format!("{r}/link\n{r}/real/sub\n{r}\n{r}/link\n{r}/real/sub\n{r}/real/sub\n/\n")
    );
    sh.run_line(&format!("cd {r}/link/missing 2>/dev/null"))
        .await?;
    assert_eq!(sh.last_status(), 1);
    assert_eq!(sh.state().cwd(), Path::new("/"));
    Ok(())
}

#[tokio::test]
async fn let_evaluates_arithmetic() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let o = out(
        &mut sh,
        dir.path(),
        "let x=3+4 y=x*2; echo $x $y $?; let 0; echo $?; let '1/0' 2>/dev/null; echo $?",
    )
    .await?;
    assert_eq!(o, "7 14 0\n1\n1\n");
    Ok(())
}

#[tokio::test]
async fn readonly_variables_cannot_change() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let o = out(
        &mut sh,
        dir.path(),
        "readonly r=1 q; unset r 2>/dev/null; echo $? $r; export r=3 2>/dev/null; echo $? $r; readonly r=4 2>/dev/null; echo $? $r",
    )
    .await?;
    assert_eq!(o, "1 1\n1 1\n1 1\n");
    // A plain assignment aborts the rest of the line, as in bash.
    sh.run_line("r=2 2>/dev/null; echo never > never.txt")
        .await?;
    assert_eq!(sh.last_status(), 1);
    assert!(read(dir.path(), "never.txt").await.is_err());
    sh.run_line("r=2 true 2>/dev/null").await?;
    assert_eq!(sh.last_status(), 1);
    assert_eq!(sh.state().var("r"), Some("1"));
    assert!(sh.state().is_readonly("r"));
    Ok(())
}

/// Infinite recursion through functions or `source` stops at the nesting
/// limit instead of overflowing the stack and aborting the process. Runs on
/// a thread with a large stack, as the `xsh` binary does.
#[test]
fn runaway_recursion_hits_the_nesting_limit() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path().to_path_buf();
    let worker = std::thread::Builder::new()
        .stack_size(512 * 1024 * 1024)
        .spawn(move || -> Result<(), String> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            rt.block_on(async {
                let mut sh = shell(&root);
                std::fs::write(root.join("self.sh"), "source ./self.sh\n")
                    .map_err(|x| x.to_string())?;
                // The limit aborts the rest of the line, so each case gets one.
                for line in [
                    "f() { f; }; f 2>/dev/null",
                    "echo f=$? >> out.txt",
                    "g() { echo $(g); }; g 2>/dev/null >/dev/null",
                    "source ./self.sh 2>/dev/null",
                    "echo s=$? >> out.txt",
                    "n=0; h() { n=$((n+1)); [ $n -lt 900 ] && h; }; h; echo n=$n >> out.txt",
                ] {
                    sh.run_line(line).await.map_err(|x| x.to_string())?;
                }
                let o = std::fs::read_to_string(root.join("out.txt")).map_err(|x| x.to_string())?;
                if o == "f=1\ns=1\nn=900\n" {
                    Ok(())
                } else {
                    Err(format!("unexpected output: {o:?}"))
                }
            })
        })?;
    worker
        .join()
        .map_err(|_| "recursion test thread panicked")??;
    Ok(())
}

#[tokio::test]
async fn unclosed_bracket_does_not_glob_with_failglob() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let o = out(
        &mut sh,
        dir.path(),
        "shopt -s failglob; i=0; while [ $i -lt 5 ]; do i=$((i + 1)); done; echo $i",
    )
    .await?;
    assert_eq!(o, "5\n");
    Ok(())
}

#[tokio::test]
async fn buffered_read_rewinds_for_external_command() -> TestResult {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("lines.txt"), "one\ntwo\nthree\nfour")?;
    let mut sh = shell(dir.path());
    let o = out(
        &mut sh,
        dir.path(),
        "{ IFS= read -r first; echo \"first=$first\"; cat; } < lines.txt",
    )
    .await?;
    assert_eq!(o, "first=one\ntwo\nthree\nfour");
    Ok(())
}

#[tokio::test]
async fn string_concat_and_append_fast_paths() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let o = out(
        &mut sh,
        dir.path(),
        "s=''; i=0; while [ $i -lt 4 ]; do s=\"$s$i,\"; i=$((i+1)); done; s+=end; echo \"$s\"; a=1; a=\"$a $((a+2))\"; echo \"$a\"; readonly r=x",
    )
    .await?;
    assert_eq!(o, "0,1,2,3,end\n1 3\n");
    sh.run_line("r+=y 2>/dev/null").await?;
    assert_eq!(sh.last_status(), 1);
    assert_eq!(sh.state().var("r"), Some("x"));
    Ok(())
}

#[tokio::test]
async fn quoted_pipe_stage_filters_lines() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let o = out(
        &mut sh,
        dir.path(),
        r#"
printf 'alpha\nNode.js\n[ERROR] --watch\nbeta\n' | "node"
printf 'alpha\nNode.js\n[ERROR] --watch\nbeta\n' | '[error]'
printf 'alpha\nNode.js\n[ERROR] --watch\nbeta\n' | "--watch"
printf 'node 8080\nnode 3000\npython 8080\n' | "node" | "8080"
pat=beta; printf 'alpha\nbeta\n' | "$pat"
printf 'a\nb\na2\n' | "a" | wc -l | tr -d ' '
printf 'a\n' | "z"; echo "miss=$?"
printf 'a\n' | "A" >/dev/null; echo "hit=$?"
printf 'hi\n' | \cat
printf 'hi\n' | "tr" a-z A-Z
printf 'hi\n' | FOO=1 "cat"
"echo" first
"#,
    )
    .await?;
    assert_eq!(
        o,
        "Node.js\n\
         [ERROR] --watch\n\
         [ERROR] --watch\n\
         node 8080\n\
         beta\n\
         2\n\
         miss=1\n\
         hit=0\n\
         hi\n\
         HI\n\
         hi\n\
         first\n"
    );
    sh.run_line(r#"printf 'one\ntwo\n' | "two" > hit.txt"#)
        .await?;
    assert_eq!(read(dir.path(), "hit.txt").await?, "two\n");
    Ok(())
}

#[tokio::test]
async fn streaming_pipelines_2_to_1_pipe_err_and_read() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let o = out(
        &mut sh,
        dir.path(),
        "sh -c 'echo out; echo err >&2' 2>&1 | sort",
    )
    .await?;
    assert_eq!(o, "err\nout\n");
    let o = out(
        &mut sh,
        dir.path(),
        "sh -c 'echo out; echo err >&2' |& sort",
    )
    .await?;
    assert_eq!(o, "err\nout\n");
    let timed = tokio::time::timeout(
        Duration::from_secs(5),
        out(
            &mut sh,
            dir.path(),
            "yes | read x; echo \"got=$x\"; yes | { read a; read b; echo \"$a,$b\"; }; while true; do echo loop; done | head -n 2",
        ),
    )
    .await
    .map_err(|_| "streaming pipeline timed out")??;
    assert_eq!(timed, "got=y\ny,y\nloop\nloop\n");
    Ok(())
}

#[tokio::test]
async fn background_functions_builtins_and_multi_stage_pgid() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let orig = sh.state().cwd().to_path_buf();
    sh.run_line("x=parent; f() { x=child; echo done > bg.txt; }; f & wait")
        .await?;
    assert_eq!(sh.state().var("x"), Some("parent"));
    assert_eq!(read(dir.path(), "bg.txt").await?, "done\n");
    sh.run_line("cd / & wait").await?;
    assert_eq!(sh.state().cwd(), orig.as_path());

    sh.run_line("sleep 0.3 | cat &").await?;
    let jobs = sh.jobs();
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].pgid.is_some());
    let o = out(&mut sh, dir.path(), "jobs -p").await?;
    assert!(!o.trim().is_empty());
    let o = out(&mut sh, dir.path(), "jobs -l").await?;
    assert!(o.contains("Running"));
    sh.run_line("wait").await?;
    assert_eq!(sh.job_count(), 0);
    Ok(())
}

#[tokio::test]
async fn stderr_pty_survives_ctrl_z_and_fg_resume() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.state_mut().set_capture_stderr(true);
    let fg = sh.state().foreground();
    let stopper = tokio::spawn(async move {
        for _ in 0..300 {
            if let Some(pid) = fg.pids().first().copied() {
                tokio::time::sleep(Duration::from_millis(80)).await;
                let _ = std::process::Command::new("kill")
                    .args(["-TSTP", &pid.to_string()])
                    .status();
                fg.request_stop();
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    });
    sh.run_line("sh -c 'echo before >&2; sleep 0.4; echo after >&2; echo ok > done.txt'")
        .await?;
    assert!(stopper.await?, "command never started");
    assert_eq!(sh.last_status(), 146);
    assert_eq!(sh.job_count(), 1);
    sh.run_line("fg > /dev/null").await?;
    assert_eq!(sh.last_status(), 0);
    assert_eq!(read(dir.path(), "done.txt").await?, "ok\n");
    assert!(sh.state().last_stderr().contains("after"));
    Ok(())
}

#[tokio::test]
async fn command_builtin_registers_foreground_and_kill_works() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let fg = sh.state().foreground();
    let killer = tokio::spawn(async move {
        for _ in 0..300 {
            if !fg.pids().is_empty() {
                return fg.signal("TERM");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        0
    });
    sh.run_line("command sleep 5").await?;
    assert!(killer.await? >= 1);
    assert_eq!(sh.last_status(), 143);

    let o = out(
        &mut sh,
        dir.path(),
        "kill -l TERM; kill -l 143; kill -0 $$; echo $?",
    )
    .await?;
    assert_eq!(o, "15\nTERM\n0\n");

    sh.run_line("sleep 30 &").await?;
    assert_eq!(sh.job_count(), 1);
    sh.run_line("kill -TERM %1; wait %1").await?;
    assert_eq!(sh.last_status(), 143);
    assert_eq!(sh.job_count(), 0);
    Ok(())
}

#[tokio::test]
async fn disown_h_r_hangup_jobs_and_wait_n() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line(
        "/usr/bin/perl -e '$SIG{HUP}=sub{exit 42}; sleep 30' & p1=$!; \
         /usr/bin/perl -e '$SIG{HUP}=sub{exit 42}; sleep 30' & p2=$!",
    )
    .await?;
    let p1 = sh.state().var("p1").ok_or("missing p1")?.to_owned();
    let p2 = sh.state().var("p2").ok_or("missing p2")?.to_owned();
    // Give both perl children a moment to install their SIGHUP handlers.
    tokio::time::sleep(Duration::from_millis(80)).await;
    sh.run_line("disown -h %1").await?;
    // %1 stays in job table with disown -h
    assert_eq!(sh.job_count(), 2);
    sh.hangup_jobs();
    // Wait briefly for %2 to exit on SIGHUP
    let mut p2_dead = false;
    for _ in 0..40 {
        let _ = sh.reap_jobs();
        sh.run_line(&format!("kill -0 {p2} 2>/dev/null")).await?;
        if sh.last_status() != 0 {
            p2_dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(p2_dead, "non-disowned job did not terminate on SIGHUP");
    // %1 exempted by `disown -h` must still be alive
    sh.run_line(&format!("kill -0 {p1} 2>/dev/null")).await?;
    assert_eq!(sh.last_status(), 0, "disown -h job was killed by SIGHUP");
    // Clean up %1
    sh.run_line(&format!("kill -KILL {p1} 2>/dev/null; wait"))
        .await?;

    // wait -n returns status of first job to finish
    sh.run_line("sleep 0.4 & sh -c 'exit 7' & wait -n; echo $? > wn.txt; wait")
        .await?;
    assert_eq!(read(dir.path(), "wn.txt").await?, "7\n");
    Ok(())
}

#[tokio::test]
async fn set_eu_traps_umask_and_exec_redirections() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("set -eu").await?;
    assert_eq!(
        sh.run_line("echo $totally_unset_var 2>/dev/null").await?,
        Flow::Exit(1)
    );
    assert_eq!(
        sh.run_line("echo $((totally_unset_var + 1)) 2>/dev/null")
            .await?,
        Flow::Exit(1)
    );

    // Subshell EXIT trap runs on subshell exit and does not run parent EXIT trap
    let mut sh2 = shell(dir.path());
    sh2.run_line("trap 'echo parent > p.txt' EXIT").await?;
    let o = out(
        &mut sh2,
        dir.path(),
        "(trap 'echo sub > sub.txt' EXIT; echo inner)",
    )
    .await?;
    assert_eq!(o, "inner\n");
    assert_eq!(read(dir.path(), "sub.txt").await?, "sub\n");
    assert!(!dir.path().join("p.txt").exists());

    // DEBUG, RETURN, and signal traps
    let o = out(
        &mut sh2,
        dir.path(),
        "f() { trap 'echo ret' RETURN; echo body; }; f",
    )
    .await?;
    assert_eq!(o, "body\nret\n");
    sh2.run_line("trap 'echo sigint > sig.txt' INT").await?;
    assert!(sh2.run_signal_trap("SIGINT").await?);
    assert_eq!(read(dir.path(), "sig.txt").await?, "sigint\n");

    // Real umask (save and restore process umask)
    let saved_mask = out(&mut sh2, dir.path(), "umask").await?.trim().to_owned();
    let umask_res: TestResult = async {
        sh2.run_line("umask 0027").await?;
        let cur = out(&mut sh2, dir.path(), "umask").await?;
        assert_eq!(cur.trim(), "0027");
        sh2.run_line("touch masked.txt").await?;
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(dir.path().join("masked.txt"))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o027, 0, "external command did not inherit umask");
        Ok(())
    }
    .await;
    let _ = sh2.run_line(&format!("umask {saved_mask}")).await;
    umask_res?;

    // Persistent `exec` redirections and extra fds (3>, >&3, 3<, <&3, 3>&-)
    let mut sh3 = shell(dir.path());
    sh3.run_line("exec 3> fd3.txt").await?;
    sh3.run_line("echo alpha >&3").await?;
    sh3.run_line("echo beta >&3").await?;
    sh3.run_line("exec 3>&-").await?;
    assert_eq!(read(dir.path(), "fd3.txt").await?, "alpha\nbeta\n");

    sh3.run_line("exec 3< fd3.txt; read a <&3; read b <&3; exec 3<&-")
        .await?;
    assert_eq!(sh3.state().var("a"), Some("alpha"));
    assert_eq!(sh3.state().var("b"), Some("beta"));

    sh3.run_line("exec > persist.txt").await?;
    sh3.run_line("echo line1").await?;
    sh3.run_line("echo line2").await?;
    assert_eq!(read(dir.path(), "persist.txt").await?, "line1\nline2\n");
    Ok(())
}

#[tokio::test]
async fn read_flags_eof_dir_error_and_glob_symlinks() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    // Sync vs async read EOF exit status both return 1
    sh.run_line("read x < /dev/null").await?;
    assert_eq!(sh.last_status(), 1);
    sh.run_line("true | read x").await?;
    assert_eq!(sh.last_status(), 1);

    // read -n and read -a
    let o = out(
        &mut sh,
        dir.path(),
        "read -n 3 ch <<< hello; echo \"$ch\"; read -a words <<< 'one two three'; echo \"${words[0]}|${words[2]}|${#words[@]}\"",
    )
    .await?;
    assert_eq!(o, "hel\none|three|3\n");

    // read -t timeout on a slow pipe
    sh.run_line("sleep 0.4 | read -t 0.05 timed_out").await?;
    assert!(
        sh.last_status() > 128,
        "expected timeout status >128, got {}",
        sh.last_status()
    );

    // Executing a directory without autocd prints "is a directory"
    std::fs::create_dir(dir.path().join("adir"))?;
    sh.run_line("./adir 2> dir.err").await?;
    assert_eq!(sh.last_status(), 126);
    assert!(
        read(dir.path(), "dir.err")
            .await?
            .contains("is a directory")
    );

    // Glob follows directory symlinks and survives symlink cycles under globstar
    let real = dir.path().join("real");
    std::fs::create_dir(&real)?;
    std::fs::write(real.join("f.txt"), "")?;
    std::os::unix::fs::symlink(&real, dir.path().join("link"))?;
    std::os::unix::fs::symlink(&real, real.join("loop"))?;
    let o = out(&mut sh, dir.path(), "echo link/*.txt").await?;
    assert_eq!(o, "link/f.txt\n");
    let o = out(&mut sh, dir.path(), "shopt -s globstar; echo real/**/*.txt").await?;
    assert!(o.contains("real/f.txt"));
    Ok(())
}

#[tokio::test]
async fn path_hash_cow_subshell_and_run_script() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    sh.run_line("/bin/echo ok >/dev/null; echo_hi=$(true); env >/dev/null")
        .await?;
    let h = out(&mut sh, dir.path(), "hash").await?;
    assert!(h.contains("env="), "expected env in hash table: {h}");
    sh.run_line("hash -d env").await?;
    let h2 = out(&mut sh, dir.path(), "hash").await?;
    assert!(!h2.contains("env="));
    sh.run_line("env >/dev/null; PATH=\"$PATH\"").await?;
    let h3 = out(&mut sh, dir.path(), "hash").await?;
    assert!(
        h3.contains("hash table empty"),
        "PATH edit should clear hash: {h3}"
    );

    // CoW subshell isolation for vars and arrays
    sh.run_line("v=outer; arr=(1 2); (v=inner; arr=(9 8); echo \"$v ${arr[@]}\" > sub.txt)")
        .await?;
    assert_eq!(read(dir.path(), "sub.txt").await?, "inner 9 8\n");
    assert_eq!(sh.state().var("v"), Some("outer"));
    let o = out(&mut sh, dir.path(), "echo \"${arr[@]}\"").await?;
    assert_eq!(o, "1 2\n");

    // run_script aborts on syntax error instead of running subsequent lines
    sh.run_script("echo first > scr.txt\nif then\necho after >> scr.txt\n")
        .await?;
    assert_eq!(sh.last_status(), 2);
    assert_eq!(read(dir.path(), "scr.txt").await?, "first\n");
    Ok(())
}

#[tokio::test]
async fn arrays_declare_pipestatus_rematch_and_special_vars() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());
    let o = out(
        &mut sh,
        dir.path(),
        r#"
arr=(a b c)
arr+=(d)
arr[1]=B
echo "${arr[0]}|${arr[1]}|${arr[-1]}|${#arr[@]}|${!arr[@]}|${arr[@]}"
unset 'arr[1]'
echo "${!arr[@]}|${arr[@]}"
declare -A map=([k1]=v1 [k2]=v2)
map[k3]=v3
echo "${map[k1]}|${map[k3]}|${#map[@]}|${!map[@]}"
declare -i n=2+3
n+=4
echo "$n"
f() {
    local -a arr=(x y)
    echo "${FUNCNAME[0]}:${arr[@]}"
}
f
echo "${arr[@]}"
false | true | sh -c 'exit 3'
echo "${PIPESTATUS[@]}"
true
echo "${PIPESTATUS[@]}"
[[ foo123bar =~ ([a-z]+)([0-9]+)([a-z]+) ]]
echo "${BASH_REMATCH[0]}|${BASH_REMATCH[1]}|${BASH_REMATCH[2]}|${BASH_REMATCH[3]}"
echo "$OSTYPE"
echo hello world >/dev/null
echo "$_"
SECONDS=10
echo $((SECONDS >= 10))
echo $((PPID > 0 && UID >= 0 && EUID >= 0 && LINENO >= 1))
"#,
    )
    .await?;
    assert_eq!(
        o,
        "a|B|d|4|0 1 2 3|a B c d\n\
         0 2 3|a c d\n\
         v1|v3|3|k1 k2 k3\n\
         9\n\
         f:x y\n\
         a c d\n\
         1 0 3\n\
         0\n\
         foo123bar|foo|123|bar\n\
         darwin\n\
         world\n\
         1\n\
         1\n"
    );

    // SHLVL increments in ShellState::from_env()
    let env_state = ShellState::from_env()?;
    let shlvl: i64 = env_state.var("SHLVL").ok_or("missing SHLVL")?.parse()?;
    assert!(shlvl >= 1);
    Ok(())
}

#[tokio::test]
async fn time_select_printf_v_nocasematch_hooks_procsubst_and_diagnostics() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut sh = shell(dir.path());

    // time and time -p
    sh.run_line("{ time true; } 2> t1.err").await?;
    assert_eq!(sh.last_status(), 0);
    let t1 = read(dir.path(), "t1.err").await?;
    assert!(t1.contains("real\t"), "{t1}");
    sh.run_line("{ time -p false; } 2> t2.err").await?;
    assert_eq!(sh.last_status(), 1);
    let t2 = read(dir.path(), "t2.err").await?;
    assert!(t2.contains("real "), "{t2}");

    // select loop
    let o = out(
        &mut sh,
        dir.path(),
        "select c in alpha beta; do echo \"$REPLY:$c\"; break; done <<< 2 2>/dev/null",
    )
    .await?;
    assert_eq!(o, "2:beta\n");

    // printf -v
    let o = out(
        &mut sh,
        dir.path(),
        "printf -v dst '%03d-%s' 7 ok; echo \"$dst\"",
    )
    .await?;
    assert_eq!(o, "007-ok\n");

    // nocasematch for case, [[ == ]], and [[ =~ ]]
    let o = out(
        &mut sh,
        dir.path(),
        "shopt -s nocasematch; case HELLO in hello) echo c;; esac; [[ Foo == foo ]] && echo g; [[ FooBar =~ ^foobar$ ]] && echo r",
    )
    .await?;
    assert_eq!(o, "c\ng\nr\n");

    // chpwd / precmd / preexec hooks preserve $?
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub)?;
    sh.run_line("chpwd() { echo chpwd >> hooks.txt; }").await?;
    sh.run_line("on_precmd() { echo precmd >> hooks.txt; }; precmd_functions=(on_precmd)")
        .await?;
    sh.run_line("preexec() { echo \"preexec:$1\" >> hooks.txt; }")
        .await?;
    sh.run_line("cd sub").await?;
    sh.run_line("false").await?;
    assert_eq!(sh.last_status(), 1);
    sh.run_precmd().await?;
    sh.run_preexec("ls -la").await?;
    assert_eq!(sh.last_status(), 1, "hooks must preserve $?");
    assert_eq!(
        read(&sub, "hooks.txt").await?,
        "chpwd\nprecmd\npreexec:ls -la\n"
    );

    // Streaming process substitution including `< <(cmd)` and `> >(cmd)`
    let o = out(
        &mut sh,
        &sub,
        "cat < <(echo from-in); echo to-out > >(cat > pout.txt); cat pout.txt; cat <(yes | head -n 2)",
    )
    .await?;
    assert_eq!(o, "from-in\nto-out\ny\ny\n");

    // Spanned diagnostics with caret and hint
    let err = sh
        .run_line("echo a\necho )")
        .await
        .err()
        .ok_or("expected parse error")?;
    assert!(err.is_parse());
    let span = err.span().ok_or("expected span")?;
    assert_eq!(span.line, 2);
    assert_eq!(span.col, 6);
    let diag = err.format_diagnostic("echo a\necho )", Some("demo.xsh"));
    assert!(diag.contains("demo.xsh:2:6"), "{diag}");
    assert!(diag.contains("2 | echo )"), "{diag}");
    assert!(diag.contains("     ^"), "{diag}");

    // Failing command tracking inside a pipeline
    sh.run_line("echo hi | rushy-pipe-missing-xyz 2>/dev/null")
        .await?;
    assert_eq!(sh.last_status(), 127);
    assert_eq!(sh.last_not_found(), Some("rushy-pipe-missing-xyz"));
    Ok(())
}
