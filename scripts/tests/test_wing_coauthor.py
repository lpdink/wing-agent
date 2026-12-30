"""Run the repository commit-msg hook in disposable Git repositories."""

import json
import os
import shutil
import socket
import subprocess
import sys

import pytest
from _repo_support import REPO_ROOT

HOOKS = [
    REPO_ROOT / ".githooks" / name for name in ("prepare-commit-msg", "commit-msg")
]
pytestmark = pytest.mark.skipif(
    not all(path.is_file() for path in HOOKS), reason="repository hooks absent"
)

SUBJECT = "feat(dev): add a feature"
COMMIT = ("commit", "--allow-empty", "-m", SUBJECT)
MESSAGE = ("log", "-1", "--format=%B")
SESSION = "private-session &x=2"
ASTRA = "Co-authored-by: GPT 6.3 Astra <gpt-6.3-astra@users.noreply.github.com>"
SOL = "Co-authored-by: GPT 6.2 Sol <gpt-6.2-sol@users.noreply.github.com>"


#: Legacy model call names used by tests below; new tests set FAKE_WING_DISPLAY directly.
DISPLAY_BY_MODEL = {
    "gpt-6.3-astra": "GPT 6.3 Astra",
    "gpt-6.2-sol": "GPT 6.2 Sol",
    "deepseek-flash": "DeepSeek Flash",
}


def display_for_model(model):
    if not model:
        return ""
    leaf = model.rsplit("/", 1)[-1]
    return DISPLAY_BY_MODEL.get(leaf, model)


@pytest.fixture
def git(tmp_path):
    env = {
        "HOME": str(tmp_path),
        "PATH": f"{tmp_path}{os.pathsep}{os.environ['PATH']}",
        "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_AUTHOR_NAME": "Developer",
        "GIT_AUTHOR_EMAIL": "dev@example.org",
        "GIT_COMMITTER_NAME": "Developer",
        "GIT_COMMITTER_EMAIL": "dev@example.org",
        "WING_HOME": str(tmp_path / ".wing"),
        "WING_SESSION_ID": SESSION,
        "FAKE_WING_LOG": str(tmp_path / "wing-calls.jsonl"),
    }
    wing = tmp_path / "wing"
    wing.write_text(
        f"#!{sys.executable}\n"
        "import json, os, sys\n"
        "from pathlib import Path\n"
        "with Path(os.environ['FAKE_WING_LOG']).open('a', encoding='utf-8') as log:\n"
        "    log.write(json.dumps({'argv': sys.argv[1:], 'session': os.environ.get('WING_SESSION_ID')}) + '\\n')\n"
        "mode = os.environ.get('FAKE_WING_MODE', 'ok')\n"
        "if mode == 'fail':\n"
        "    sys.exit(1)\n"
        "if mode == 'bad-json':\n"
        "    print('not json')\n"
        "    sys.exit(0)\n"
        "display = os.environ.get('FAKE_WING_DISPLAY', '')\n"
        "print(json.dumps({'model_display_name': display}))\n"
    )
    wing.chmod(0o755)

    def run(*args, check=True, stdin="", **overrides):
        values = dict(overrides)
        if "FAKE_WING_DISPLAY" not in values:
            values["FAKE_WING_DISPLAY"] = display_for_model(
                values.get("WING_MODEL_NAME", env.get("WING_MODEL_NAME"))
            )
        result = subprocess.run(
            ["git", *args],
            cwd=tmp_path,
            env={k: v for k, v in (env | values).items() if v is not None},
            input=stdin,
            timeout=10,
            check=check,
            text=True,
            capture_output=True,
        )
        for private in ("private-session", "private-provider", "private-label"):
            assert private not in result.stdout + result.stderr
        assert not (tmp_path / "injected").exists()
        return result

    run("init", "--template=", "-b", "main")
    hooks = tmp_path / ".git" / "hooks"
    hooks.mkdir()
    for hook in HOOKS:
        shutil.copy2(hook, hooks)
    return run


def test_model_trailers_survive_amend_and_model_switch(git):
    peer = (
        "Co-authored-by: Peer <peer@example.org>\nSigned-off-by: Dev <dev@example.org>"
    )
    model = "private-provider/gpt-6.3-astra"
    git(*COMMIT, "-m", peer, WING_MODEL_NAME=model)
    for current in (model, "gpt-6.2-sol"):
        git("commit", "--amend", "--no-edit", "--allow-empty", WING_MODEL_NAME=current)
    saved = git("log", "-1", "--format=%an <%ae>%n%B").stdout.rstrip()
    assert saved == f"Developer <dev@example.org>\n{SUBJECT}\n\n{peer}\n{ASTRA}\n{SOL}"
    assert (
        git("log", "-1", "--format=%(trailers:key=Co-authored-by)").stdout.count("<")
        == 3
    )


def test_linked_worktree_uses_its_own_edit_message(git):
    git(*COMMIT, WING_SESSION_ID="")
    git("worktree", "add", "linked", "-b", "feature")
    git(
        "-C",
        "linked",
        *COMMIT,
        WING_MODEL_NAME="gpt-6.3-astra",
    )
    assert git(*MESSAGE, "feature").stdout.rstrip() == f"{SUBJECT}\n\n{ASTRA}"
    assert git(*MESSAGE).stdout.rstrip() == SUBJECT


def test_manual_and_generated_commits_are_unchanged(git, tmp_path):
    model = "gpt-6.3-astra"
    result = git(*COMMIT, WING_SESSION_ID=None, WING_MODEL_NAME=model)
    assert "Wing:" not in result.stderr
    git("switch", "-c", "topic")
    (tmp_path / "change").write_text("change")
    git("add", "change")
    git("commit", "-m", SUBJECT, WING_MODEL_NAME="gpt-6.2-sol")
    git("switch", "main")
    git("merge", "--no-ff", "topic", "-m", SUBJECT, WING_MODEL_NAME=model)
    git("revert", "--no-edit", "-m", "1", "HEAD", WING_MODEL_NAME=model)
    git("commit", "--allow-empty", "--fixup=HEAD", WING_MODEL_NAME=model)
    for prefix in ("amend! ", "squash! ", "Merge ", "Revert "):
        git("commit", "--allow-empty", "-m", prefix + SUBJECT, WING_MODEL_NAME=model)
    history = git("log", "--format=%B").stdout
    assert history.count("Co-authored-by:") == 1
    assert (
        "Co-authored-by: GPT 6.2 Sol <gpt-6.2-sol@users.noreply.github.com>" in history
    )


def test_only_valid_worktree_message_is_edited(git, tmp_path):
    if git("hook", "run", "--ignore-missing", "pre-commit", check=False).returncode:
        pytest.skip("git hook run is unavailable")
    path = tmp_path / ".git" / "COMMIT_EDITMSG"
    model = "private-provider/gpt-6.3-astra"
    args = ("hook", "run", "commit-msg", "--")

    def hook(target):
        return git(*args, target, WING_MODEL_NAME=model, check=False)

    for target in (tmp_path / "pr-title", tmp_path / "COMMIT_EDITMSG"):
        target.write_text(SUBJECT)
        assert hook(target).returncode == 0
        assert target.read_text() == SUBJECT
    for msg, code in (
        ("bad subject", 1),
        ("fix(dev): 中文", 1),
        ("# only a comment\n", 0),
        ("", 0),
    ):
        path.write_text(msg)
        assert hook(path).returncode == code
        assert path.read_text() == msg

    head = f"# template\r\n{SUBJECT}\r\n\r\nBody\r\n"
    tail = "\r\n# 注释\r\n# -------- >8 --------\r\n+ 中文 diff\r\n"
    path.write_bytes((head + tail).encode())
    path.chmod(0o664)
    assert hook(path).returncode == 0
    assert path.stat().st_mode & 0o777 == 0o664
    trailer = ASTRA
    assert path.read_bytes() == (head + "\r\n" + trailer + "\r\n" + tail).encode()
    existing = (
        f"{SUBJECT}\n\nCo-Authored-By: Alias <GPT-6.3-ASTRA@users.noreply.github.com>\n"
    )
    path.write_text(existing)
    assert hook(path).returncode == 0
    assert path.read_text() == existing

    path.write_text(SUBJECT)
    marker = path.with_suffix(".wing-template")
    marker.symlink_to(path)
    assert hook(path).returncode == 0
    assert path.read_text() == SUBJECT and not marker.is_symlink()


def test_session_alone_does_nothing_and_does_not_query_a_gateway(git, tmp_path):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.setblocking(False)
        result = git(*COMMIT, WING_GATEWAY_PORT=str(listener.getsockname()[1]))
        assert result.stderr == ""
        assert not (tmp_path / "wing-calls.jsonl").exists()
        assert git(*MESSAGE).stdout.strip() == SUBJECT
        with pytest.raises(BlockingIOError):
            listener.accept()


def test_untrusted_names_block_and_never_produce_trailers(git):
    for name in (
        "Codex",
        "Wing Executor",
        "private-label",
        "gpt-9.99o-turbo",
        "gpt-6.3-astra\n",
        "bad\r/gpt-6.3-sol",
        "gpt-6.3-sol <a@b>",
        "$(touch injected)/gpt-6.3-sol",
    ):
        result = git(*COMMIT, WING_MODEL_NAME=name, check=False)
        assert result.returncode != 0
        assert "阻止提交" in result.stderr
        assert git("rev-parse", "--verify", "HEAD", check=False).returncode != 0


def test_session_id_matches_cli_hygiene_without_disclosing_values(git):
    for session in ("   ", "  private-session  ", "界" * 42 + "ab"):
        result = git(*COMMIT, WING_MODEL_NAME="gpt-6.3-astra", WING_SESSION_ID=session)
        assert "Wing:" not in result.stderr
        assert git(*MESSAGE).stdout.strip() == f"{SUBJECT}\n\n{ASTRA}"
    for session in (
        "",
        ".private-session",
        "a..b",
        "a/b",
        "a\\b",
        "private-session\n",
        "\t",
        "a\x7f",
        "界" * 43,
        b"\xff",
    ):
        result = git(*COMMIT, WING_MODEL_NAME="gpt-6.3-astra", WING_SESSION_ID=session)
        assert "WING_SESSION_ID 无效，跳过 Co-authored-by" in result.stderr
        assert git(*MESSAGE).stdout.strip() == SUBJECT


@pytest.mark.parametrize(
    ("model", "name"),
    [
        ("deepseek-flash", "DeepSeek Flash"),
        ("gpt-6.2-sol", "GPT 6.2 Sol"),
        ("gpt-6.3-astra", "GPT 6.3 Astra"),
    ],
)
def test_whitelisted_model_names_keep_their_versions_and_suffixes(git, model, name):
    git(*COMMIT, WING_MODEL_NAME=f"private-provider/{model}")
    assert git(*MESSAGE).stdout.rstrip() == (
        f"{SUBJECT}\n\nCo-authored-by: {name} <{model}@users.noreply.github.com>"
    )


def test_normalized_display_and_original_author_are_not_credited_twice(git):
    git(*COMMIT, WING_MODEL_NAME="alias", FAKE_WING_DISPLAY="GPT 6.3-Astra")
    git(
        "commit",
        "--allow-empty",
        "--amend",
        "--no-edit",
        WING_MODEL_NAME="alias",
        FAKE_WING_DISPLAY="GPT 6.3 Astra",
    )
    assert git(*MESSAGE).stdout.rstrip() == f"{SUBJECT}\n\n{ASTRA}"
    git(
        *COMMIT,
        "--author=Alias <GPT-6.3-ASTRA@users.noreply.github.com>",
        WING_MODEL_NAME="alias",
        FAKE_WING_DISPLAY="GPT 6.3 Astra",
    )
    assert git(*MESSAGE).stdout.strip() == SUBJECT


@pytest.mark.parametrize(
    "cfg",
    [
        "trailer.separators==:",
        "trailer.separators==",
        "trailer.co-authored-by.key=Collaborator",
    ],
)
def test_local_trailer_settings_do_not_duplicate_a_model(git, cfg):
    model = "gpt-6.3-astra"
    git(*COMMIT, WING_MODEL_NAME=model)
    git(
        "-c",
        cfg,
        "commit",
        "--allow-empty",
        "--amend",
        "--no-edit",
        WING_MODEL_NAME=model,
    )
    assert git(*MESSAGE).stdout.rstrip() == f"{SUBJECT}\n\n{ASTRA}"
    assert git("log", "-1", "--format=%(trailers:only)").stdout.strip() == ASTRA


@pytest.mark.parametrize("verbose", [False, True])
def test_editor_amend_with_custom_comments_keeps_all_trailers(git, tmp_path, verbose):
    (tmp_path / "change").write_text("中文 diff\n")
    git("add", "change")
    peer = "Co-authored-by: Peer <peer@example.org>"
    git(*COMMIT, "-m", peer, WING_MODEL_NAME="gpt-6.3-astra")
    flags = ["-v"] if verbose else []
    git(
        "-c",
        "core.commentChar=;",
        "commit",
        "--amend",
        *flags,
        GIT_EDITOR="true",
        WING_MODEL_NAME="gpt-6.2-sol",
    )
    assert (
        git("log", "-1", "--format=%(trailers:only)").stdout.strip()
        == f"{peer}\n{ASTRA}\n{SOL}"
    )


@pytest.mark.parametrize("prefix", ["//", "Co"])
def test_multichar_comment_and_scissors_in_verbose_commit(git, tmp_path, prefix):
    config = ("-c", f"core.commentString={prefix}")
    if not git(*config, "stripspace", "--comment-lines", stdin="x\n").stdout.startswith(
        prefix
    ):
        pytest.skip("Git does not support core.commentString")
    (tmp_path / "change").write_text("中文 diff\n")
    git("add", "change")
    result = git(
        *config,
        *COMMIT,
        "-e",
        "-v",
        "-m",
        f"# keep this line\n{prefix} 中文注释",
        GIT_EDITOR="true",
        WING_MODEL_NAME="gpt-6.3-astra",
    )
    raw = (tmp_path / ".git" / "COMMIT_EDITMSG").read_text()
    assert f"{prefix} ------------------------ >8" in raw and "+中文 diff" in raw
    expected = f"{SUBJECT}\n\n# keep this line"
    if prefix == "Co":
        assert "注释前缀会隐藏署名" in result.stderr and ASTRA not in raw
    else:
        expected += f"\n\n{ASTRA}"
    assert git(*MESSAGE).stdout.strip() == expected


@pytest.mark.parametrize(
    "args", [("-c", "commit.template=template", "commit"), ("commit", "-t", "template")]
)
def test_template_abort_preserves_index_and_edited_template_gets_credit(
    git, tmp_path, args
):
    git(*COMMIT, WING_SESSION_ID="")
    before = git("rev-parse", "HEAD").stdout
    (tmp_path / "change").write_text("staged\n")
    git("add", "change")
    (tmp_path / "template").write_text(SUBJECT + "\n")
    model = "gpt-6.3-astra"
    for flags, editor in (
        ((), "true"),
        (("--no-edit",), "true"),
        (("--no-status",), "true"),
        ((), "echo '# comment' >>"),
        ((), "echo 'Signed-off-by: Dev <dev@example.org>' >>"),
    ):
        result = git(
            *args, *flags, GIT_EDITOR=editor, WING_MODEL_NAME=model, check=False
        )
        assert result.returncode != 0 and "did not edit" in result.stderr
        assert git("rev-parse", "HEAD").stdout == before
        assert git("diff", "--cached", "--name-only").stdout.strip() == "change"
    git(*args, GIT_EDITOR="echo 'fix(dev): edited' >", WING_MODEL_NAME=model)
    assert git(*MESSAGE).stdout.strip() == f"fix(dev): edited\n\n{ASTRA}"
    assert not (tmp_path / ".git" / "COMMIT_EDITMSG.wing-template").exists()


def test_template_marker_failure_keeps_git_abort_and_reports_the_cause(git, tmp_path):
    (tmp_path / "template").write_text(SUBJECT + "\n")
    (tmp_path / ".git" / "COMMIT_EDITMSG.wing-template").mkdir()
    result = git(
        "commit",
        "--allow-empty",
        "-t",
        "template",
        GIT_EDITOR="true",
        WING_MODEL_NAME="gpt-6.3-astra",
        check=False,
    )
    assert result.returncode != 0 and "did not edit" in result.stderr
    assert "无法处理模板摘要" in result.stderr and "无法添加" not in result.stderr


def test_canceled_editor_does_not_affect_explicit_message(git, tmp_path):
    (tmp_path / "template").write_text(SUBJECT + "\n")
    model = "gpt-6.3-astra"
    canceled = git(
        "commit",
        "--allow-empty",
        "-t",
        "template",
        GIT_EDITOR="false",
        WING_MODEL_NAME=model,
        check=False,
    )
    assert canceled.returncode != 0
    git(*COMMIT, WING_MODEL_NAME=model)
    assert git(*MESSAGE).stdout.strip() == f"{SUBJECT}\n\n{ASTRA}"
    assert not (tmp_path / ".git" / "COMMIT_EDITMSG.wing-template").exists()


def test_ambiguous_comment_prefix_leaves_manual_credit_intact(git):
    peer = "Co-authored-by: Peer <peer@example.org>"
    result = git(
        "-c",
        "core.commentChar=auto",
        *COMMIT,
        "-m",
        peer,
        WING_MODEL_NAME="gpt-6.3-astra",
    )
    assert "跳过 Co-authored-by" in result.stderr
    assert git(*MESSAGE).stdout.strip() == f"{SUBJECT}\n\n{peer}"


def test_display_name_comes_from_wing_info_not_model_name(git):
    git(
        *COMMIT,
        WING_MODEL_NAME="private-provider/unknown-alias",
        FAKE_WING_DISPLAY="DeepSeek Flash",
    )
    assert git(*MESSAGE).stdout.strip() == (
        f"{SUBJECT}\n\n"
        "Co-authored-by: DeepSeek Flash <deepseek-flash@users.noreply.github.com>"
    )


@pytest.mark.parametrize(
    "display",
    ["deepseek-flash", "DeepSeek-Flash", "  DEEPSEEK   FLASH  ", "DeepSeek_Flash"],
)
def test_display_names_normalize_to_whitelist_casing(git, display):
    git(*COMMIT, WING_MODEL_NAME="anything", FAKE_WING_DISPLAY=display)
    assert git(*MESSAGE).stdout.strip() == (
        f"{SUBJECT}\n\n"
        "Co-authored-by: DeepSeek Flash <deepseek-flash@users.noreply.github.com>"
    )


@pytest.mark.parametrize("display", ["", "private-label", "GPT 9", "DeepSeek Flash\n"])
def test_missing_or_unlisted_display_name_blocks_commit_with_guidance(git, display):
    result = git(
        *COMMIT, WING_MODEL_NAME="anything", FAKE_WING_DISPLAY=display, check=False
    )
    assert result.returncode != 0
    assert "已阻止提交" in result.stderr
    assert "wing info" in result.stderr
    assert "MODEL_DISPLAY_NAMES" in result.stderr
    assert "DeepSeek Flash" in result.stderr
    assert git("rev-parse", "--verify", "HEAD", check=False).returncode != 0


@pytest.mark.parametrize("mode", ["fail", "bad-json"])
def test_wing_info_failure_blocks_commit(git, mode):
    result = git(*COMMIT, WING_MODEL_NAME="anything", FAKE_WING_MODE=mode, check=False)
    assert result.returncode != 0
    assert "已阻止提交" in result.stderr
    assert git("rev-parse", "--verify", "HEAD", check=False).returncode != 0


def test_hook_queries_wing_info_for_current_session(git, tmp_path):
    git(*COMMIT, WING_MODEL_NAME="anything", FAKE_WING_DISPLAY="DeepSeek Flash")
    calls = [
        json.loads(line)
        for line in (tmp_path / "wing-calls.jsonl").read_text().splitlines()
    ]
    assert calls == [{"argv": ["info", "--json", "--", SESSION], "session": SESSION}]
