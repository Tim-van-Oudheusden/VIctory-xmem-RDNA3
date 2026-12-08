"""Unit tests for repeatable one-commit rollback, branch return, and checkout setup-impact checks."""

from __future__ import annotations

import subprocess
import tempfile
import unittest
from pathlib import Path

from victory_launcher import host
from victory_launcher.core.launcher_config import LauncherConfig
from victory_launcher.core.updates import UpdateState
from victory_launcher.core.version_control import (
    build_branch_catalog,
    checkout_new_tracking_branch_command,
    detect_changed_setup_steps,
    fetch_branch_command,
    ff_merge_remote_branch_command,
    parse_commit_line,
    parse_ls_remote_heads,
    resolve_channel_remote,
    return_to_branch_command,
    revert_one_commit_command,
    set_upstream_command,
    validate_branch_name,
    validate_remote_name,
)


def _git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _init_repo(repo: Path) -> None:
    repo.mkdir(parents=True, exist_ok=True)
    _git(repo, "init", "-b", "main")
    _git(repo, "config", "user.name", "Test User")
    _git(repo, "config", "user.email", "test@example.com")


def _commit_all(repo: Path, message: str) -> str:
    _git(repo, "add", "-A")
    _git(repo, "commit", "-m", message)
    return _git(repo, "rev-parse", "HEAD")


class VersionControlTests(unittest.TestCase):
    def test_parse_commit_line_and_branch_validation(self) -> None:
        sha = "a" * 40
        info = parse_commit_line(f"{sha}\x1faaaaaaa\x1f2026-12-08\x1ffix: sample subject\n")
        assert info is not None
        self.assertEqual(info.sha, sha)
        self.assertEqual(info.short_sha, "aaaaaaa")
        self.assertEqual(info.date_iso, "2026-12-08")
        self.assertEqual(info.subject, "fix: sample subject")
        self.assertIn("aaaaaaa", info.label)
        self.assertIsNone(parse_commit_line("not-a-commit"))

        self.assertEqual(validate_branch_name("main"), "main")
        self.assertEqual(validate_branch_name("fix/rdna4-sqc"), "fix/rdna4-sqc")
        for bad in ("", "-f", "--hard", "a..b", "/lead", "trail/", "bad space"):
            with self.assertRaises(ValueError):
                validate_branch_name(bad)

    def test_detect_changed_setup_steps(self) -> None:
        self.assertEqual(detect_changed_setup_steps(["README.md", "docs/ARCHITECTURE-PERF.md"]), [])
        self.assertEqual(detect_changed_setup_steps(["patches/mesa.patch"]), ["mesa"])
        self.assertEqual(detect_changed_setup_steps(["patches/vkd3d.patch"]), ["vkd3d"])
        self.assertEqual(
            detect_changed_setup_steps(
                ["patches/mesa.patch", "setup.sh", "crates/victory-shader/src/fork.rs"],
                setup_sh_diff="-RADV_BUILD_ID=(aaa 111)\n+RADV_BUILD_ID=(bbb 222)\n",
                revision_diff="-pub const FORK_TRANSLATOR_REVISION: u32 = 14;\n+pub const FORK_TRANSLATOR_REVISION: u32 = 15;\n",
            ),
            ["mesa", "build", "shaders", "warm"],
        )
        self.assertEqual(
            detect_changed_setup_steps(
                ["setup.sh"],
                setup_sh_diff="+DXVK=(https://example.invalid/dxvk.tar.gz deadbeef)\n+FSR4_FG=(https://example.invalid/fg.dll cafebabe)\n",
            ),
            ["dlls", "prefix", "fsr4"],
        )
        self.assertEqual(
            detect_changed_setup_steps(
                ["crates/victory-gpu/src/pipeline/known.rs"],
                revision_diff='+pub const SHADOW_REVISION: &str = "shadow-bounds-2";\n',
            ),
            ["build", "warm"],
        )

    def test_repeatable_one_commit_revert_and_return_on_real_git_repo(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "VIctory-xmem"
            _init_repo(repo)

            # C1: initial checkout
            (repo / "run.sh").write_text("#!/bin/bash\n", encoding="utf-8")
            (repo / "run.conf.default").write_text("VICTORY_FSR=\n", encoding="utf-8")
            (repo / "setup.sh").write_text(
                "MESA=(https://example.invalid/mesa.git mesa-26.3.1)\n"
                "RADV_BUILD_ID=(1111111111111111111111111111111111111111 aaaaaaaaaaaaaaaa)\n"
                "VKD3D=(https://example.invalid/vkd3d.git deadbeef)\n",
                encoding="utf-8",
            )
            (repo / "patches").mkdir()
            (repo / "patches" / "mesa.patch").write_text("mesa v1\n", encoding="utf-8")
            (repo / "patches" / "vkd3d.patch").write_text("vkd3d v1\n", encoding="utf-8")
            (repo / "crates" / "victory-shader" / "src").mkdir(parents=True)
            (repo / "crates" / "victory-shader" / "src" / "fork.rs").write_text(
                "pub const FORK_TRANSLATOR_REVISION: u32 = 13;\n",
                encoding="utf-8",
            )
            (repo / "README.md").write_text("v1\n", encoding="utf-8")
            c1 = _commit_all(repo, "chore: initial baseline")

            # C2: Mesa + RADV_BUILD_ID + shader translator bump
            (repo / "patches" / "mesa.patch").write_text("mesa v2\n", encoding="utf-8")
            (repo / "setup.sh").write_text(
                "MESA=(https://example.invalid/mesa.git mesa-26.3.1)\n"
                "RADV_BUILD_ID=(2222222222222222222222222222222222222222 bbbbbbbbbbbbbbbb)\n"
                "VKD3D=(https://example.invalid/vkd3d.git deadbeef)\n",
                encoding="utf-8",
            )
            (repo / "crates" / "victory-shader" / "src" / "fork.rs").write_text(
                "pub const FORK_TRANSLATOR_REVISION: u32 = 14;\n",
                encoding="utf-8",
            )
            c2 = _commit_all(repo, "perf!: bump mesa and translator")

            # C3: vkd3d patch update
            (repo / "patches" / "vkd3d.patch").write_text("vkd3d v2\n", encoding="utf-8")
            c3 = _commit_all(repo, "fix(vkd3d): update patch")

            # C4: docs only
            (repo / "README.md").write_text("v4 docs\n", encoding="utf-8")
            c4 = _commit_all(repo, "docs: update readme")

            # Untracked run.conf must NEVER block rollback or be touched.
            (repo / "run.conf").write_text("VICTORY_FSR=quality\n", encoding="utf-8")

            # On main @ C4
            h4 = host.query_version_history(repo)
            self.assertFalse(h4.is_detached)
            self.assertEqual(h4.current_branch, "main")
            self.assertTrue(h4.can_revert)
            self.assertFalse(h4.dirty_tracked)
            assert h4.head is not None and h4.parent is not None
            self.assertEqual(h4.head.sha, c4)
            self.assertEqual(h4.parent.sha, c3)
            self.assertEqual(host.preview_checkout_impact(repo, "HEAD~1"), [])

            # Revert #1: C4 -> C3 (repeatable)
            res1 = host.run_sync(revert_one_commit_command(repo))
            self.assertEqual(res1.returncode, 0, res1.stderr)
            h3 = host.query_version_history(repo, saved_return_branch="main")
            self.assertTrue(h3.is_detached)
            self.assertEqual(h3.return_branch, "main")
            self.assertEqual(h3.commits_behind_return, 1)
            self.assertTrue(h3.can_revert)
            self.assertTrue(h3.can_return_to_branch)
            assert h3.head is not None and h3.parent is not None
            self.assertEqual(h3.head.sha, c3)
            self.assertEqual(h3.parent.sha, c2)
            self.assertEqual(host.preview_checkout_impact(repo, "HEAD~1"), ["vkd3d"])

            # Revert #2: C3 -> C2 (repeatable)
            res2 = host.run_sync(revert_one_commit_command(repo))
            self.assertEqual(res2.returncode, 0, res2.stderr)
            h2 = host.query_version_history(repo, saved_return_branch="main")
            self.assertEqual(h2.commits_behind_return, 2)
            assert h2.head is not None and h2.parent is not None
            self.assertEqual(h2.head.sha, c2)
            self.assertEqual(h2.parent.sha, c1)
            self.assertEqual(
                host.preview_checkout_impact(repo, "HEAD~1"),
                ["mesa", "build", "shaders", "warm"],
            )

            # Revert #3: C2 -> C1 (root commit — cannot revert further)
            res3 = host.run_sync(revert_one_commit_command(repo))
            self.assertEqual(res3.returncode, 0, res3.stderr)
            h1 = host.query_version_history(repo)  # Also verifies auto-inference of `main` without saved_return_branch!
            self.assertEqual(h1.return_branch, "main")
            self.assertEqual(h1.commits_behind_return, 3)
            self.assertFalse(h1.can_revert)
            self.assertIn("oldest commit", h1.revert_unavailable_reason)
            assert h1.head is not None
            self.assertEqual(h1.head.sha, c1)

            # Dirty tracked edit is detected cleanly
            (repo / "README.md").write_text("dirty\n", encoding="utf-8")
            h1_dirty = host.query_version_history(repo, saved_return_branch="main")
            self.assertTrue(h1_dirty.dirty_tracked)
            self.assertIn("1 modified", h1_dirty.dirty_reason)
            _git(repo, "checkout", "--", "README.md")

            # Return to main: back at C4, run.conf untouched
            ret = host.run_sync(return_to_branch_command(repo, "main"))
            self.assertEqual(ret.returncode, 0, ret.stderr)
            h_back = host.query_version_history(repo)
            self.assertFalse(h_back.is_detached)
            self.assertEqual(h_back.current_branch, "main")
            assert h_back.head is not None
            self.assertEqual(h_back.head.sha, c4)
            self.assertEqual((repo / "run.conf").read_text(encoding="utf-8"), "VICTORY_FSR=quality\n")

    def test_detached_update_check_resolves_return_branch_upstream(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            remote = root / "remote.git"
            _git(root, "init", "--bare", "-b", "main", str(remote))

            local = root / "local"
            _git(root, "clone", str(remote), str(local))
            _git(local, "config", "user.name", "Test")
            _git(local, "config", "user.email", "test@example.com")
            (local / "README.md").write_text("one\n", encoding="utf-8")
            c1 = _commit_all(local, "first")
            (local / "README.md").write_text("two\n", encoding="utf-8")
            c2 = _commit_all(local, "second")
            _git(local, "push", "-u", "origin", "main")

            # Revert 1 commit into detached HEAD at c1
            res = host.run_sync(revert_one_commit_command(local))
            self.assertEqual(res.returncode, 0, res.stderr)

            status = host.check_repo_updates(local, saved_return_branch="main")
            self.assertEqual(status.state, UpdateState.UPDATE_AVAILABLE)
            self.assertEqual(status.local_sha, c1)
            self.assertEqual(status.remote_sha, c2)
            self.assertEqual(status.return_branch, "main")
            self.assertEqual(status.commits_behind_branch, 1)
            self.assertEqual(status.tracking_ref, "origin/main")

    def test_launcher_config_roundtrips_revert_origin_branches(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg_path = Path(tmp) / "launcher.json"
            cfg = LauncherConfig(
                repo_path="/tmp/repo",
                revert_origin_branches={"/tmp/repo": "main"},
            )
            cfg.save(cfg_path)
            loaded = LauncherConfig.load(cfg_path)
            self.assertEqual(loaded.revert_origin_branches, {"/tmp/repo": "main"})

    def test_branch_catalog_curated_channels_and_future_unstable_discovery(self) -> None:
        sha_main = "1" * 40
        sha_test = "2" * 40
        sha_unstable = "3" * 40
        ls_out = (
            f"{sha_main}\trefs/heads/main\n"
            f"{sha_test}\trefs/heads/test\n"
            f"{'4' * 40}\trefs/heads/fix/some-pr\n"
        )
        heads = parse_ls_remote_heads(ls_out)
        self.assertEqual(heads["main"], sha_main)
        self.assertEqual(heads["test"], sha_test)
        self.assertEqual(resolve_channel_remote(["fork", "origin"]), "origin")
        self.assertEqual(resolve_channel_remote(["fork"]), "fork")
        self.assertEqual(validate_remote_name("origin"), "origin")
        with self.assertRaises(ValueError):
            validate_remote_name("--upload-pack=bad")

        cat_now = build_branch_catalog(
            remote="origin",
            current_branch="main",
            is_detached=False,
            remote_heads=heads,
            local_branches=["main"],
            remote_checked=True,
        )
        self.assertEqual([c.branch for c in cat_now.channels], ["main", "test"])
        self.assertEqual(cat_now.future_channels, ("unstable",))
        assert cat_now.active_channel is not None
        self.assertEqual(cat_now.active_channel.title, "Main (Stable)")

        # Once `unstable` is created on GitHub, it appears automatically with zero launcher edits.
        heads_with_unstable = dict(heads, unstable=sha_unstable)
        cat_later = build_branch_catalog(
            remote="origin",
            current_branch="fix/my-local",
            is_detached=False,
            remote_heads=heads_with_unstable,
            local_branches=["main", "fix/my-local"],
            remote_checked=True,
        )
        self.assertEqual([c.branch for c in cat_later.channels], ["main", "test", "unstable", "fix/my-local"])
        self.assertEqual(cat_later.future_channels, ())
        custom = cat_later.channel_for("fix/my-local")
        assert custom is not None
        self.assertFalse(custom.is_curated)

    def test_end_to_end_branch_switch_to_test_and_unstable_on_real_git_repo(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            remote = root / "remote.git"
            _git(root, "init", "--bare", "-b", "main", str(remote))

            seed = root / "seed"
            _git(root, "clone", str(remote), str(seed))
            _git(seed, "config", "user.name", "Maintainer")
            _git(seed, "config", "user.email", "maint@example.com")
            (seed / "patches").mkdir()
            (seed / "patches" / "mesa.patch").write_text("mesa main\n", encoding="utf-8")
            (seed / "README.md").write_text("main\n", encoding="utf-8")
            c_main = _commit_all(seed, "chore: main baseline")
            _git(seed, "push", "-u", "origin", "main")

            # Create `test` branch on origin with a Mesa patch change
            _git(seed, "checkout", "-b", "test")
            (seed / "patches" / "mesa.patch").write_text("mesa test v1\n", encoding="utf-8")
            c_test1 = _commit_all(seed, "fix(radv): test branch fix")
            _git(seed, "push", "-u", "origin", "test")

            # User clones only default branch (`main`)
            user = root / "user"
            _git(root, "clone", "--single-branch", "-b", "main", str(remote), str(user))
            (user / "run.conf").write_text("VICTORY_FSR=quality\n", encoding="utf-8")

            # Live discovery sees `main` + `test` (and notes `unstable` as future)
            cat1 = host.query_branch_catalog(user, check_remote=True)
            self.assertEqual([c.branch for c in cat1.channels], ["main", "test"])
            self.assertEqual(cat1.future_channels, ("unstable",))
            test_ch = cat1.channel_for("test")
            assert test_ch is not None
            self.assertTrue(test_ch.available_on_remote)
            self.assertFalse(test_ch.available_locally)

            # Switch user from `main` -> `test`: fetch + ensure refspec + create tracking branch
            self.assertEqual(host.run_sync(fetch_branch_command(user, "origin", "test")).returncode, 0)
            host.ensure_remote_branch_refspec(user, "origin", "test")
            self.assertEqual(
                host.preview_checkout_impact(user, "refs/remotes/origin/test"),
                ["mesa"],
            )
            self.assertEqual(
                host.run_sync(checkout_new_tracking_branch_command(user, "origin", "test")).returncode,
                0,
            )
            h_test = host.query_version_history(user)
            self.assertEqual(h_test.current_branch, "test")
            assert h_test.head is not None
            self.assertEqual(h_test.head.sha, c_test1)
            self.assertEqual((user / "run.conf").read_text(encoding="utf-8"), "VICTORY_FSR=quality\n")

            # Maintainer advances `origin/test` and publishes `origin/unstable`
            (seed / "README.md").write_text("test v2\n", encoding="utf-8")
            c_test2 = _commit_all(seed, "docs: test v2")
            _git(seed, "push", "origin", "test")
            _git(seed, "checkout", "-b", "unstable")
            (seed / "README.md").write_text("unstable v1\n", encoding="utf-8")
            c_unstable = _commit_all(seed, "feat: experimental unstable")
            _git(seed, "push", "-u", "origin", "unstable")

            # User switches back to `main`, sees `unstable` automatically discovered
            self.assertEqual(host.run_sync(return_to_branch_command(user, "main")).returncode, 0)
            cat2 = host.query_branch_catalog(user, check_remote=True)
            self.assertEqual([c.branch for c in cat2.channels], ["main", "test", "unstable"])
            self.assertEqual(cat2.future_channels, ())

            # Switching back to existing local `test` fetches and fast-forwards to c_test2
            self.assertEqual(host.run_sync(fetch_branch_command(user, "origin", "test")).returncode, 0)
            self.assertEqual(host.run_sync(return_to_branch_command(user, "test")).returncode, 0)
            self.assertEqual(host.run_sync(set_upstream_command(user, "origin", "test")).returncode, 0)
            self.assertTrue(host.can_fast_forward_to_ref(user, "refs/remotes/origin/test"))
            self.assertEqual(host.run_sync(ff_merge_remote_branch_command(user, "origin", "test")).returncode, 0)
            h_test2 = host.query_version_history(user)
            assert h_test2.head is not None
            self.assertEqual(h_test2.head.sha, c_test2)
            self.assertEqual(c_main != c_test2, True)

            # Switching to newly published `unstable` works identically
            self.assertEqual(host.run_sync(fetch_branch_command(user, "origin", "unstable")).returncode, 0)
            host.ensure_remote_branch_refspec(user, "origin", "unstable")
            self.assertEqual(
                host.run_sync(checkout_new_tracking_branch_command(user, "origin", "unstable")).returncode,
                0,
            )
            h_unst = host.query_version_history(user)
            self.assertEqual(h_unst.current_branch, "unstable")
            assert h_unst.head is not None
            self.assertEqual(h_unst.head.sha, c_unstable)


if __name__ == "__main__":
    unittest.main()
