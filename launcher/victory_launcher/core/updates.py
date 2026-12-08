"""Non-destructive repository version / commit update checker.

Uses read-only `git rev-parse`, `git symbolic-ref`, and `git ls-remote` queries
so checking for updates NEVER mutates the working tree, git refs, or `run.conf`.
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import UTC, datetime
from enum import Enum


class UpdateState(Enum):
    """High-level repository update check outcome."""

    UP_TO_DATE = "up-to-date"
    UPDATE_AVAILABLE = "update-available"
    LOCAL_AHEAD = "local-ahead"
    OFFLINE = "offline"
    NO_TRACKING_BRANCH = "no-tracking-branch"
    NOT_GIT_REPO = "not-git-repo"
    ERROR = "error"


@dataclass(frozen=True)
class UpdateStatus:
    """Result of one non-destructive update check."""

    state: UpdateState
    local_sha: str = ""
    remote_sha: str = ""
    local_branch: str = ""
    tracking_ref: str = ""  # e.g. "fork/main" or "origin/rdna2-3"
    remote_name: str = ""
    remote_branch: str = ""
    message: str = ""
    checked_at_utc: str = ""
    return_branch: str = ""
    commits_behind_branch: int = 0

    @property
    def local_short(self) -> str:
        return self.local_sha[:7] if self.local_sha else ""

    @property
    def remote_short(self) -> str:
        return self.remote_sha[:7] if self.remote_sha else ""


def parse_upstream_ref(upstream_ref: str) -> tuple[str, str] | None:
    """Split `<remote>/<branch>` (e.g. `origin/rdna2-3` or `fork/feat/launcher`)."""
    cleaned = upstream_ref.strip()
    if not cleaned or "/" not in cleaned:
        return None
    remote, branch = cleaned.split("/", 1)
    if not remote or not branch:
        return None
    return remote, branch


def parse_ls_remote_sha(output: str, branch: str) -> str:
    """Extract the 40-hex commit SHA for `refs/heads/<branch>` from `git ls-remote` output."""
    target_ref = f"refs/heads/{branch}"
    fallback = ""
    for line in output.splitlines():
        parts = line.strip().split()
        if len(parts) < 2:
            continue
        sha, ref = parts[0], parts[1]
        if len(sha) != 40 or not all(c in "0123456789abcdefABCDEF" for c in sha):
            continue
        if ref == target_ref:
            return sha.lower()
        if not fallback:
            fallback = sha.lower()
    return fallback


def classify_update_check(
    *,
    local_sha: str,
    local_branch: str,
    tracking_ref: str,
    remote_sha: str,
    ls_remote_ok: bool,
    ls_remote_error: str = "",
    remote_is_ancestor_of_local: bool = False,
    return_branch: str = "",
    commits_behind_branch: int = 0,
    checked_at: datetime | None = None,
) -> UpdateStatus:
    """Classify the update state from pure git query outputs."""
    ts = (checked_at or datetime.now(tz=UTC)).strftime("%Y-%m-%d %H:%M UTC")
    local_clean = local_sha.strip().lower()
    remote_clean = remote_sha.strip().lower()

    if not local_clean:
        return UpdateStatus(
            state=UpdateState.NOT_GIT_REPO,
            message="Repository folder is not a git checkout.",
            checked_at_utc=ts,
        )

    parsed_upstream = parse_upstream_ref(tracking_ref)
    if parsed_upstream is None:
        return UpdateStatus(
            state=UpdateState.NO_TRACKING_BRANCH,
            local_sha=local_clean,
            local_branch=local_branch,
            message=(
                f"On {local_branch or local_clean[:7]} with no upstream tracking branch configured."
            ),
            checked_at_utc=ts,
        )
    remote_name, remote_branch = parsed_upstream

    if not ls_remote_ok:
        err_lower = ls_remote_error.lower()
        is_offline = any(
            token in err_lower
            for token in (
                "could not resolve host",
                "unable to access",
                "network is unreachable",
                "temporary failure",
                "timed out",
                "connection refused",
                "could not read from remote",
            )
        )
        return UpdateStatus(
            state=UpdateState.OFFLINE if is_offline else UpdateState.ERROR,
            local_sha=local_clean,
            local_branch=local_branch,
            tracking_ref=tracking_ref,
            remote_name=remote_name,
            remote_branch=remote_branch,
            message=(
                f"Offline — could not reach {tracking_ref} (currently on {local_clean[:7]})."
                if is_offline
                else f"Could not check {tracking_ref}: {ls_remote_error.strip() or 'git ls-remote failed'}"
            ),
            checked_at_utc=ts,
        )

    if not remote_clean:
        return UpdateStatus(
            state=UpdateState.NO_TRACKING_BRANCH,
            local_sha=local_clean,
            local_branch=local_branch,
            tracking_ref=tracking_ref,
            remote_name=remote_name,
            remote_branch=remote_branch,
            message=f"Branch {remote_branch} was not found on remote {remote_name}.",
            checked_at_utc=ts,
        )

    if local_clean == remote_clean:
        return UpdateStatus(
            state=UpdateState.UP_TO_DATE,
            local_sha=local_clean,
            remote_sha=remote_clean,
            local_branch=local_branch,
            tracking_ref=tracking_ref,
            remote_name=remote_name,
            remote_branch=remote_branch,
            message=f"Up to date ({local_clean[:7]}) with {tracking_ref}.",
            checked_at_utc=ts,
            return_branch=return_branch,
            commits_behind_branch=commits_behind_branch,
        )

    if remote_is_ancestor_of_local:
        return UpdateStatus(
            state=UpdateState.LOCAL_AHEAD,
            local_sha=local_clean,
            remote_sha=remote_clean,
            local_branch=local_branch,
            tracking_ref=tracking_ref,
            remote_name=remote_name,
            remote_branch=remote_branch,
            message=f"Local branch is ahead of {tracking_ref} ({local_clean[:7]} vs {remote_clean[:7]}).",
            checked_at_utc=ts,
            return_branch=return_branch,
            commits_behind_branch=commits_behind_branch,
        )

    rollback_note = ""
    if not local_branch and return_branch:
        rollback_note = f" · reverted from {return_branch}"
    return UpdateStatus(
        state=UpdateState.UPDATE_AVAILABLE,
        local_sha=local_clean,
        remote_sha=remote_clean,
        local_branch=local_branch,
        tracking_ref=tracking_ref,
        remote_name=remote_name,
        remote_branch=remote_branch,
        message=(
            f"Update available on {tracking_ref} ({local_clean[:7]} → {remote_clean[:7]}{rollback_note})."
        ),
        checked_at_utc=ts,
        return_branch=return_branch,
        commits_behind_branch=commits_behind_branch,
    )


def can_safely_fast_forward(git_status_porcelain: str) -> tuple[bool, str]:
    """Verify no tracked files have uncommitted edits before running `git pull --ff-only`.

    Untracked files (e.g., `run.conf` is gitignored anyway, and local notes) do
    not block a fast-forward pull unless tracked files are modified.
    """
    dirty_tracked: list[str] = []
    for line in git_status_porcelain.splitlines():
        if not line or line.startswith("?? "):
            continue
        dirty_tracked.append(line)
    if dirty_tracked:
        return (
            False,
            f"Working tree has {len(dirty_tracked)} modified tracked file(s). "
            "Commit or stash your changes before pulling.",
        )
    return True, "Working tree is clean for fast-forward pull (run.conf will not be touched)."
