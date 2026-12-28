"""Run the repository commit-msg hook in disposable Git repositories."""

import os
import shutil
import socket
import subprocess

import pytest
from _repo_support import REPO_ROOT

SUBJECT = "feat(dev): add a feature"
COMMIT = ("commit", "--allow-empty", "-m", SUBJECT)
MESSAGE = ("log", "-1", "--format=%B")
SESSION = "private-session &x=2"
ASTRA = "Co-authored-by: GPT 6.3 Astra <gpt-6.3-astra@users.noreply.github.com>"
SOL = "Co-authored-by: GPT 6.2 Sol <gpt-6.2-sol@users.noreply.github.com>"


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
    }
    wing = tmp_path / "wing"
    wing.write_text("#!/bin/sh\ntouch wing-called\nexit 1\n")
    wing.chmod(0o755)

    def run(*args, check=True, **overrides):
        result = subprocess.run(
            ["git", *args],
            cwd=tmp_path,
            env=env | overrides,
            timeout=5,
            check=check,
            text=True,
            capture_output=True,
        )
        for private in ("private-session", "private-provider", "private-label"):
            assert private not in result.stdout + result.stderr
        assert not (tmp_path / "wing-called").exists()
        assert not (tmp_path / "injected").exists()
        return result

    run("init", "--template=", "-b", "main")
    hooks = tmp_path / ".git" / "hooks"
    hooks.mkdir()
    for hook in ("prepare-commit-msg", "commit-msg"):
        shutil.copy2(REPO_ROOT / ".githooks" / hook, hooks)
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
    git(
        *COMMIT,
        WING_SESSION_ID="",
        WING_MODEL_NAME=model,
    )
    git("switch", "-c", "topic")
    (tmp_path / "change").write_text("change")
    git("add", "change")
    git("commit", "-m", SUBJECT, WING_MODEL_NAME="gpt-4o")
    git("switch", "main")
    git("merge", "--no-ff", "topic", "-m", SUBJECT, WING_MODEL_NAME=model)
    git("revert", "--no-edit", "-m", "1", "HEAD", WING_MODEL_NAME=model)
    git("commit", "--allow-empty", "--fixup=HEAD", WING_MODEL_NAME=model)
    for prefix in ("amend! ", "squash! ", "Merge ", "Revert "):
        git("commit", "--allow-empty", "-m", prefix + SUBJECT, WING_MODEL_NAME=model)
    history = git("log", "--format=%B").stdout
    assert history.count("Co-authored-by:") == 1
    assert "Co-authored-by: GPT 4o <gpt-4o@users.noreply.github.com>" in history


def test_only_valid_worktree_message_is_edited(git, tmp_path):
    path = tmp_path / ".git" / "COMMIT_EDITMSG"
    model = "private-provider/claude-sonnet-4-20250514"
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
    assert hook(path).returncode == 0
    trailer = "Co-authored-by: Claude Sonnet 4-20250514 <claude-sonnet-4-20250514@users.noreply.github.com>"
    assert path.read_bytes() == (head + "\r\n" + trailer + "\r\n" + tail).encode()
    existing = f"{SUBJECT}\n\nCo-Authored-By: Alias <CLAUDE-SONNET-4-20250514@users.noreply.github.com>\n"
    path.write_text(existing)
    assert hook(path).returncode == 0
    assert path.read_text() == existing


def test_session_alone_does_not_query_a_gateway_or_credit_a_model(git):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.setblocking(False)
        result = git(*COMMIT, WING_GATEWAY_PORT=str(listener.getsockname()[1]))
        assert "跳过 Co-authored-by" in result.stderr
        assert git(*MESSAGE).stdout.strip() == SUBJECT
        with pytest.raises(BlockingIOError):
            listener.accept()


def test_untrusted_names_and_invalid_sessions_never_produce_trailers(git):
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
        result = git(*COMMIT, WING_MODEL_NAME=name)
        assert "跳过 Co-authored-by" in result.stderr
        assert git(*MESSAGE).stdout.strip() == SUBJECT
    for session in ("", "  ", "bad\nsession", "x" * 129):
        git(*COMMIT, WING_MODEL_NAME="gpt-6.3-astra", WING_SESSION_ID=session)
    assert "Co-authored-by" not in git("log", "--format=%B").stdout


@pytest.mark.parametrize(
    ("model", "name"),
    [
        ("deepseek-flash", "DeepSeek Flash"),
        ("gpt-5.3-codex", "GPT 5.3 Codex"),
        ("gpt-5.4", "GPT 5.4"),
        ("gemini-2.5-flash", "Gemini 2.5 Flash"),
        ("deepseek-v3.2", "DeepSeek V3.2"),
    ],
)
def test_full_model_names_keep_their_versions_and_suffixes(git, model, name):
    git(*COMMIT, WING_MODEL_NAME=f"private-provider/{model}")
    assert git(*MESSAGE).stdout.rstrip() == (
        f"{SUBJECT}\n\nCo-authored-by: {name} <{model}@users.noreply.github.com>"
    )


def test_normalized_version_and_original_author_are_not_credited_twice(git):
    git(*COMMIT, WING_MODEL_NAME="claude-sonnet-4-5")
    git(
        "commit",
        "--allow-empty",
        "--amend",
        "--no-edit",
        WING_MODEL_NAME="claude-sonnet-4.5",
    )
    assert git(*MESSAGE).stdout.rstrip() == (
        f"{SUBJECT}\n\nCo-authored-by: Claude Sonnet 4.5 <claude-sonnet-4.5@users.noreply.github.com>"
    )
    git(
        *COMMIT,
        "--author=Alias <GPT-6.3-ASTRA@users.noreply.github.com>",
        WING_MODEL_NAME="gpt-6.3-astra",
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
