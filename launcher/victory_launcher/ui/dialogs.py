"""Native Libadwaita dialogs for VIctory Launcher (folder picker, prune confirm, hardware opt-in, updates)."""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")

from gi.repository import Adw, Gdk, Gio, GLib, Gtk, Pango

from victory_launcher import host
from victory_launcher.core.cache_status import PipelineCacheFolder, format_bytes
from victory_launcher.core.recommendations import RecommendationPlan
from victory_launcher.core.settings_catalog import DisplaySetting, lookup_setting
from victory_launcher.core.steam import (
    ExistingSteamShortcut,
    SteamAccount,
    SteamShortcutOptions,
    SteamShortcutSpec,
    build_steam_shortcut_spec,
    format_manual_command,
    inspect_steam_root,
)
from victory_launcher.core.updates import UpdateState, UpdateStatus, diagnostic_update_warning
from victory_launcher.core.version_control import (
    BranchChannel,
    VersionHistoryState,
    format_step_list,
)
from victory_launcher.ui.markup import esc, make_action_row
from victory_launcher.ui.responsive import ResponsivePage


def choose_folder(
    parent: Gtk.Window,
    *,
    title: str,
    initial_path: str = "",
    on_selected: Callable[[Path], None],
) -> None:
    """Open a native GTK4 folder chooser dialog."""
    dialog = Gtk.FileDialog(title=title)
    if initial_path:
        p = Path(initial_path).expanduser()
        if p.is_dir():
            dialog.set_initial_folder(Gio.File.new_for_path(str(p)))

    def _done(dlg: Gtk.FileDialog, res: Gio.AsyncResult) -> None:
        try:
            gfile = dlg.select_folder_finish(res)
        except GLib.Error:
            return
        if gfile is not None and (path := gfile.get_path()):
            raw = Path(path)
            resolved = host.resolve_portal_path(raw)
            on_selected(resolved if resolved is not None else raw)

    dialog.select_folder(parent, None, _done)


def show_prune_confirmation_dialog(
    parent: Gtk.Window,
    *,
    prunable: list[PipelineCacheFolder],
    active: PipelineCacheFolder | None,
    on_confirm: Callable[[], None],
) -> None:
    """Ask explicit confirmation listing exact old cache folders and GB to be freed."""
    total_bytes = sum(f.size_bytes for f in prunable)
    lines = [
        f"Remove {len(prunable)} old pipeline cache folder(s) and free {format_bytes(total_bytes)}?",
        "",
        "Folders to delete:",
    ]
    for folder in prunable:
        lines.append(f"• {folder.name}  ({format_bytes(folder.size_bytes)}, {folder.pso_count:,} PSOs)")
    if active is not None:
        lines.append("")
        lines.append(f"Active cache kept untouched: {active.name}")

    dialog = Adw.AlertDialog(
        heading="Prune Old Pipeline Caches?",
        body="\n".join(lines),
    )
    dialog.add_response("cancel", "Cancel")
    dialog.add_response("prune", f"Delete & Free {format_bytes(total_bytes)}")
    dialog.set_response_appearance("prune", Adw.ResponseAppearance.DESTRUCTIVE)
    dialog.set_default_response("cancel")
    dialog.set_close_response("cancel")

    def _on_response(_dlg: Adw.AlertDialog, response: str) -> None:
        if response == "prune":
            on_confirm()

    dialog.connect("response", _on_response)
    dialog.present(parent)


def show_hardware_recommendations_dialog(
    parent: Gtk.Window,
    *,
    plan: RecommendationPlan,
    display_settings: list[DisplaySetting],
    on_apply: Callable[[dict[str, str]], None],
    on_decline: Callable[[], None],
) -> None:
    """Show side-by-side hardware recommendations with explicit Apply or Decline choices."""
    dialog = Adw.Dialog(
        title="Recommended Settings for Your Hardware",
        content_width=760,
        content_height=600,
    )

    toolbar = Adw.ToolbarView()
    header = Adw.HeaderBar()
    toolbar.add_top_bar(header)

    page = ResponsivePage()
    hw = plan.profile
    intro_group = Adw.PreferencesGroup(
        title=esc(plan.tier_label),
        description=esc(
            f"Detected {hw.gpu.model} ({hw.gpu.arch.value}, {hw.gpu.vram_gb_label}), "
            f"{hw.cpu.model}, {hw.ram_gb_label} RAM"
            + (f", {hw.display_resolution}" if hw.display_resolution else "")
            + ". Nothing is written to run.conf unless you click Apply."
        ),
    )
    page.add(intro_group)

    if plan.advisories:
        adv_group = Adw.PreferencesGroup(title="Hardware Notes")
        for adv in plan.advisories:
            row = make_action_row(adv.title, adv.detail)
            icon_name = (
                "dialog-error-symbolic"
                if adv.severity == "error"
                else ("dialog-warning-symbolic" if adv.severity == "warning" else "dialog-information-symbolic")
            )
            row.add_prefix(Gtk.Image.new_from_icon_name(icon_name))
            adv_group.add(row)
        page.add(adv_group)

    rec_group = Adw.PreferencesGroup(
        title="Side-by-Side Comparison",
        description="Uncheck any row you prefer to leave untouched.",
    )
    checks: dict[str, Gtk.CheckButton] = {}
    for rec in plan.recommendations:
        meta = lookup_setting(display_settings, rec.key)
        title = meta.title if meta else rec.key
        cur_txt = meta.label_for(rec.current) if meta else (rec.current or "Default")
        rec_txt = meta.label_for(rec.recommended) if meta else rec.recommended
        status_line = (
            f"Already matches ({rec_txt})"
            if rec.already_matches
            else f"Current: {cur_txt}  →  Recommended: {rec_txt}"
        )
        row = make_action_row(
            title,
            f"{status_line}\n{rec.reason}",
        )
        row.set_tooltip_text(f"{rec.key}={rec.recommended}")
        check = Gtk.CheckButton(active=(not rec.already_matches), valign=Gtk.Align.CENTER)
        if rec.already_matches:
            check.set_sensitive(False)
        row.add_prefix(check)
        checks[rec.key] = check
        rec_group.add(row)
    page.add(rec_group)

    toolbar.set_content(page)

    footer = Gtk.Box(
        orientation=Gtk.Orientation.HORIZONTAL,
        spacing=12,
        margin_top=10,
        margin_bottom=10,
        margin_start=16,
        margin_end=16,
    )
    decline_btn = Gtk.Button(label="Decline & Keep Current Settings")
    spacer = Gtk.Box(hexpand=True)
    apply_btn = Gtk.Button(label="Apply Selected to run.conf")
    apply_btn.add_css_class("suggested-action")
    if not plan.actionable_changes:
        apply_btn.set_sensitive(False)
        apply_btn.set_label("Already Matches Recommendations")

    def _on_decline(_btn: Gtk.Button) -> None:
        on_decline()
        dialog.close()

    def _on_apply(_btn: Gtk.Button) -> None:
        selected = {k for k, cb in checks.items() if cb.get_active()}
        edits = plan.to_edits(selected)
        if edits:
            on_apply(edits)
        dialog.close()

    decline_btn.connect("clicked", _on_decline)
    apply_btn.connect("clicked", _on_apply)
    footer.append(decline_btn)
    footer.append(spacer)
    footer.append(apply_btn)
    toolbar.add_bottom_bar(footer)

    dialog.set_child(toolbar)
    dialog.present(parent)


def show_update_details_dialog(
    parent: Gtk.Window,
    *,
    status: UpdateStatus,
    on_pull_and_check: Callable[[], None],
) -> None:
    """Show commit comparison and offer a safe fast-forward pull (preserving run.conf)."""
    lines = [status.message]
    if status.local_short and status.remote_short:
        branch_desc = status.local_branch or (
            f"detached from {status.return_branch}" if status.return_branch else "detached"
        )
        lines.append("")
        lines.append(f"Local commit:  {status.local_short} ({branch_desc})")
        lines.append(f"Remote commit: {status.remote_short} ({status.tracking_ref})")
    if status.checked_at_utc:
        lines.append(f"Last checked:  {status.checked_at_utc}")
    lines.append("")
    if not status.local_branch and status.return_branch:
        lines.append(
            f"Pulling will first return to `{status.return_branch}`, then run `git pull --ff-only` "
            "(only when your working tree is clean) without touching run.conf. Setup & build checks run automatically afterwards."
        )
    else:
        lines.append(
            "Pulling runs `git pull --ff-only` (only when your working tree is clean) and never alters "
            "your existing run.conf. Setup, driver, and build checks run automatically afterwards."
        )

    dialog = Adw.AlertDialog(
        heading="Repository Update Status",
        body="\n".join(lines),
    )
    dialog.add_response("close", "Close")
    if status.state is UpdateState.UPDATE_AVAILABLE:
        btn_lbl = (
            f"Return to {status.return_branch} & Pull"
            if (not status.local_branch and status.return_branch)
            else "Pull Safely (ff-only)"
        )
        dialog.add_response("pull", btn_lbl)
        dialog.set_response_appearance("pull", Adw.ResponseAppearance.SUGGESTED)
    dialog.set_default_response("close")
    dialog.set_close_response("close")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        if resp == "pull":
            on_pull_and_check()

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def show_revert_confirmation_dialog(
    parent: Gtk.Window,
    *,
    history: VersionHistoryState,
    predicted_steps: list[str],
    on_confirm: Callable[[], None],
) -> None:
    """Confirm stepping back one commit (`git checkout --detach HEAD~1`) with setup-impact preview."""
    if history.head is None or history.parent is None:
        return

    origin_branch = history.current_branch or history.return_branch
    next_depth = (history.commits_behind_return + 1) if history.is_detached else 1
    lines = [
        f"Current commit:  {history.head.label}",
        f"Previous commit: {history.parent.label}",
    ]
    if origin_branch:
        noun = "commit" if next_depth == 1 else "commits"
        lines.append(f"Rollback depth:  {next_depth} {noun} behind {origin_branch}")
    lines.append("")
    if predicted_steps:
        lines.append("Setup / build steps touched by this commit:")
        lines.append(f"• {format_step_list(predicted_steps)}")
    else:
        lines.append("This commit did not change setup, driver, or Rust source files.")
    lines.append("")
    lines.append(
        "This checks out the previous commit in detached mode without changing your branch, "
        "run.conf, saves, or caches. Setup & readiness checks run automatically afterwards, "
        "and you can click Revert again to step back further."
    )

    dialog = Adw.AlertDialog(
        heading="Revert to Previous Version?",
        body="\n".join(lines),
    )
    dialog.add_response("cancel", "Cancel")
    dialog.add_response("revert", f"Revert to {history.parent.short_sha}")
    dialog.set_response_appearance("revert", Adw.ResponseAppearance.SUGGESTED)
    dialog.set_default_response("cancel")
    dialog.set_close_response("cancel")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        if resp == "revert":
            on_confirm()

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def show_return_to_branch_dialog(
    parent: Gtk.Window,
    *,
    history: VersionHistoryState,
    predicted_steps: list[str],
    on_confirm: Callable[[], None],
) -> None:
    """Confirm returning from detached rollback back to the user's branch."""
    if not history.return_branch:
        return

    lines = []
    if history.head is not None:
        lines.append(f"Current commit: {history.head.label}")
    if history.return_target is not None:
        lines.append(f"Branch tip ({history.return_branch}): {history.return_target.label}")
    lines.append("")
    if predicted_steps:
        lines.append("Setup / build steps touched when returning:")
        lines.append(f"• {format_step_list(predicted_steps)}")
    else:
        lines.append("No setup, driver, or Rust source changes detected between here and the branch tip.")
    lines.append("")
    lines.append(
        "Your run.conf, saves, and caches stay untouched. Setup & readiness checks will run automatically afterwards."
    )

    dialog = Adw.AlertDialog(
        heading=f"Return to {history.return_branch}?",
        body="\n".join(lines),
    )
    dialog.add_response("cancel", "Cancel")
    dialog.add_response("return", f"Return to {history.return_branch}")
    dialog.set_response_appearance("return", Adw.ResponseAppearance.SUGGESTED)
    dialog.set_default_response("cancel")
    dialog.set_close_response("cancel")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        if resp == "return":
            on_confirm()

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def show_switch_branch_dialog(
    parent: Gtk.Window,
    *,
    current_label: str,
    target: BranchChannel,
    predicted_steps: list[str],
    will_fetch: bool,
    on_confirm: Callable[[], None],
) -> None:
    """Confirm switching the repository checkout to another GitHub release branch/channel."""
    remote_ref = f"{target.remote}/{target.branch}" if target.remote else target.branch
    sha_note = f" ({target.remote_short})" if target.remote_short else ""
    lines = [
        f"Current: {current_label}",
        f"Target:  {target.title} · {remote_ref}{sha_note}",
        "",
        target.description,
    ]
    if target.branch in ("test", "unstable"):
        lines.append("")
        lines.append(
            "Testing branches may require rebuilding patched Mesa, VIctory, shaders, or pipelines. "
            "You can switch back to Main (Stable) anytime from the home screen."
        )
    if predicted_steps:
        lines.append("")
        lines.append("Setup / build steps touched by this switch:")
        lines.append(f"• {format_step_list(predicted_steps)}")
    elif will_fetch:
        lines.append("")
        lines.append(
            f"Xmemlauncher will fetch the latest commits from {remote_ref}, switch safely, and "
            "automatically check whether any setup, driver, build, or cache steps need to run again."
        )
    lines.append("")
    lines.append("Your run.conf, saves, and caches are never modified.")

    dialog = Adw.AlertDialog(
        heading=f"Switch to {target.title}?",
        body="\n".join(lines),
    )
    dialog.add_response("cancel", "Cancel")
    dialog.add_response("switch", f"Switch to {target.branch}")
    dialog.set_response_appearance("switch", Adw.ResponseAppearance.SUGGESTED)
    dialog.set_default_response("cancel")
    dialog.set_close_response("cancel")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        if resp == "switch":
            on_confirm()

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def open_uri(parent: Gtk.Window, uri: str) -> None:
    """Open a web address in the default browser (through the OpenURI portal in Flatpak)."""
    Gtk.UriLauncher.new(uri).launch(parent, None, None, None)


def show_in_folder(parent: Gtk.Window, path: Path) -> None:
    """Open the file manager at `path`, with the file selected where the file manager supports it."""
    Gtk.FileLauncher.new(Gio.File.new_for_path(str(path))).open_containing_folder(parent, None, None, None)


def show_diagnostic_report_dialog(
    parent: Gtk.Window,
    *,
    report_path: Path,
    issue_url: str,
    highlights: list[str],
    fluxer_note: str,
    on_copy: Callable[[], None],
    update_status: UpdateStatus | None = None,
    on_pull_update: Callable[[], None] | None = None,
) -> None:
    """Tell the user where the report is and how to send it (GitHub issue or Fluxer DM)."""
    found = (
        f"It found {len(highlights)} line{'s' if len(highlights) != 1 else ''} that look like errors; "
        "they are listed at the top of the file."
        if highlights
        else "No error-looking lines were found, so describe what happened as well as you can."
    )
    stale_warning = diagnostic_update_warning(update_status)
    body_parts = []
    if stale_warning:
        body_parts.append(f"Update available: {stale_warning}")
    body_parts.append(found)
    body_parts.append(
        "Report on GitHub opens a new issue with your system details filled in. Attach the file by "
        "dragging it into the issue's text box."
    )
    body_parts.append(fluxer_note)
    dialog = Adw.AlertDialog(
        heading="Diagnostic Report Created",
        body="\n\n".join(body_parts),
    )

    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
    path_label = Gtk.Label(label=report_path.name, xalign=0, selectable=True, wrap=True)
    path_label.add_css_class("report-path")
    path_label.set_tooltip_text(str(report_path))
    folder_label = Gtk.Label(label=str(report_path.parent), xalign=0, wrap=True, selectable=True)
    folder_label.add_css_class("caption")
    folder_label.add_css_class("dimmed")
    copy_btn = Gtk.Button()
    copy_btn.add_css_class("flat")
    copy_content = Adw.ButtonContent(icon_name="edit-copy-symbolic", label="Copy Report Text")
    copy_btn.set_child(copy_content)

    def _copied(_b: Gtk.Button) -> None:
        on_copy()
        copy_content.set_label("Copied")

    copy_btn.connect("clicked", _copied)
    card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2)
    card.add_css_class("card")
    card.set_margin_top(4)
    inner = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2, margin_top=10, margin_bottom=10,
                    margin_start=12, margin_end=12)
    inner.append(path_label)
    inner.append(folder_label)
    card.append(inner)
    folder_btn = Gtk.Button()
    folder_btn.add_css_class("flat")
    folder_btn.set_child(Adw.ButtonContent(icon_name="folder-open-symbolic", label="Show in Folder"))
    folder_btn.connect("clicked", lambda _b: show_in_folder(parent, report_path))
    actions = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6, halign=Gtk.Align.CENTER)
    actions.append(folder_btn)
    actions.append(copy_btn)
    box.append(card)
    box.append(actions)
    dialog.set_extra_child(box)

    dialog.add_response("close", "Close")
    dialog.add_response("github", "Report on GitHub")
    if stale_warning and on_pull_update is not None:
        dialog.add_response("pull", "Pull Update First")
        dialog.set_response_appearance("pull", Adw.ResponseAppearance.SUGGESTED)
        dialog.set_default_response("pull")
    else:
        dialog.set_response_appearance("github", Adw.ResponseAppearance.SUGGESTED)
        dialog.set_default_response("github")
    dialog.set_close_response("close")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        if resp == "pull" and on_pull_update is not None:
            on_pull_update()
        elif resp == "github":
            show_in_folder(parent, report_path)
            open_uri(parent, issue_url)

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def ask_clone_location(
    parent: Gtk.Window,
    *,
    default_parent: Path,
    on_confirm: Callable[[Path, str], None],
) -> None:
    """Ask where to put a new checkout: a parent folder and a folder name."""
    dialog = Adw.AlertDialog(
        heading="Download VIctory xmem",
        body=(
            "The launcher clones the repository with git into a new folder. Builds, caches and saves "
            "will live there too, so pick a disk with about 20 GB free."
        ),
    )
    chosen = {"parent": default_parent}
    group = Adw.PreferencesGroup()
    parent_row = make_action_row("Inside", str(default_parent))
    browse = Gtk.Button(label="Change…", valign=Gtk.Align.CENTER)
    parent_row.add_suffix(browse)
    name_row = Adw.EntryRow(title="Folder Name")
    name_row.set_text("VIctory-xmem")
    group.add(parent_row)
    group.add(name_row)
    dialog.set_extra_child(group)

    def _picked(path: Path) -> None:
        chosen["parent"] = path
        parent_row.set_subtitle(str(path))

    browse.connect(
        "clicked",
        lambda _b: choose_folder(parent, title="Folder to Download Into", initial_path=str(chosen["parent"]),
                                 on_selected=_picked),
    )
    dialog.add_response("cancel", "Cancel")
    dialog.add_response("clone", "Download")
    dialog.set_response_appearance("clone", Adw.ResponseAppearance.SUGGESTED)
    dialog.set_default_response("clone")
    dialog.set_close_response("cancel")

    def _on_resp(_dlg: Adw.AlertDialog, resp: str) -> None:
        name = name_row.get_text().strip()
        if resp == "clone" and name:
            on_confirm(chosen["parent"], name)

    dialog.connect("response", _on_resp)
    dialog.present(parent)


def show_steam_shortcut_dialog(
    parent: Gtk.Window,
    *,
    repo: Path,
    accounts: list[SteamAccount],
    steam_running: bool,
    flatpak_launcher_installed: bool,
    flatpak_bin: str,
    flatpak_steam_permitted: bool | None,
    on_save: Callable[[SteamAccount, SteamShortcutSpec], None],
    on_remove: Callable[[SteamAccount, str], None],
    on_grant_flatpak_permission: Callable[[Callable[[bool, str], None]], None],
) -> None:
    """Configure and write/update/remove a Non-Steam Game shortcut in Steam's shortcuts.vdf."""
    dialog = Adw.Dialog(
        title="Add to Steam",
        content_width=700,
        content_height=650,
    )

    toolbar = Adw.ToolbarView()
    header = Adw.HeaderBar()
    toolbar.add_top_bar(header)

    page = ResponsivePage()

    state: dict[str, object] = {
        "accounts": list(accounts),
        "flatpak_permitted": flatpak_steam_permitted,
        "custom_name_edited": False,
        "updating_name": False,
        "last_spec": None,
    }

    # --- 1. Steam Account group ---
    account_group = Adw.PreferencesGroup(
        title="Steam Installation",
        description=esc(
            "Writes a Non-Steam Game entry to Steam's shortcuts.vdf (keeping a .xmemlauncher.bak backup "
            "and preserving all existing shortcuts, collections, and playtime)."
        ),
    )

    account_row = Adw.ComboRow(title="Steam Account")
    account_group.add(account_row)

    browse_row = make_action_row(
        "Custom Steam Folder",
        "Use Browse if your Steam install is in a non-standard folder.",
    )
    browse_btn = Gtk.Button(label="Browse…", valign=Gtk.Align.CENTER)
    browse_row.add_suffix(browse_btn)
    account_group.add(browse_row)

    existing_row = make_action_row("Shortcut Status", "Checking…")
    existing_row.set_subtitle_selectable(True)
    account_group.add(existing_row)
    page.add(account_group)

    # --- 2. Shortcut Options group ---
    opts_group = Adw.PreferencesGroup(title="Shortcut Options")

    name_row = Adw.EntryRow(title="Shortcut Name")
    name_row.set_text("VIctory-xmem")
    opts_group.add(name_row)

    mode_row = Adw.ComboRow(
        title="Launch Mode",
        subtitle="Direct Play launches the game immediately via --play without opening Xmemlauncher.",
    )
    mode_row.set_model(Gtk.StringList.new(["Direct Play (--play)", "Open Xmemlauncher"]))
    mode_row.set_selected(0)
    opts_group.add(mode_row)

    gamescope_row = Adw.ComboRow(
        title="Gamescope Wrapper",
        subtitle="Automatic uses your saved Gamescope settings on Desktop and skips nested Gamescope inside Steam Gaming Mode.",
    )
    gamescope_row.set_model(
        Gtk.StringList.new(
            [
                "Automatic (recommended)",
                "Always skip Gamescope (--no-gamescope)",
                "Always use saved Gamescope (--gamescope)",
            ]
        )
    )
    gamescope_row.set_selected(0)
    opts_group.add(gamescope_row)

    no_overlay_row = Adw.SwitchRow(
        title="Disable Steam Vulkan Overlay (--no-overlay)",
        subtitle="Turn on only if Steam's Vulkan overlay layer causes issues on your driver.",
    )
    opts_group.add(no_overlay_row)

    run_stale_row = Adw.SwitchRow(
        title="Allow Stale Build (--run-stale)",
        subtitle="Start victory.exe even if git commits are newer than your last build.",
    )
    opts_group.add(run_stale_row)

    extra_row = Adw.EntryRow(title="Extra Overrides (optional, e.g. MUTE=1)")
    opts_group.add(extra_row)
    page.add(opts_group)

    # --- 3. Compatibility & Preview group ---
    compat_group = Adw.PreferencesGroup(title=esc("Compatibility & Command Preview"))

    flatpak_perm_row = make_action_row(
        "Flatpak Steam Host Permission",
        "Checking com.valvesoftware.Steam permissions…",
    )
    flatpak_perm_icon = Gtk.Image.new_from_icon_name("dialog-warning-symbolic")
    flatpak_perm_row.add_prefix(flatpak_perm_icon)
    grant_perm_btn = Gtk.Button(label="Grant Permission", valign=Gtk.Align.CENTER)
    grant_perm_btn.add_css_class("suggested-action")
    flatpak_perm_row.add_suffix(grant_perm_btn)
    flatpak_perm_row.set_visible(False)
    compat_group.add(flatpak_perm_row)

    running_row = make_action_row(
        "Steam Is Currently Running",
        "Restart Steam after saving so the new or updated shortcut appears "
        "(or close Steam first so it cannot overwrite shortcuts.vdf on exit).",
    )
    running_row.add_prefix(Gtk.Image.new_from_icon_name("dialog-information-symbolic"))
    running_row.set_visible(steam_running)
    compat_group.add(running_row)

    preview_card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
    preview_card.add_css_class("card")
    preview_inner = Gtk.Box(
        orientation=Gtk.Orientation.VERTICAL,
        spacing=6,
        margin_top=10,
        margin_bottom=10,
        margin_start=12,
        margin_end=12,
    )
    preview_header = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
    preview_title = Gtk.Label(label="Steam Shortcut Fields", xalign=0, hexpand=True)
    preview_title.add_css_class("heading")
    copy_cmd_btn = Gtk.Button()
    copy_cmd_btn.add_css_class("flat")
    copy_cmd_content = Adw.ButtonContent(icon_name="edit-copy-symbolic", label="Copy Command")
    copy_cmd_btn.set_child(copy_cmd_content)
    preview_header.append(preview_title)
    preview_header.append(copy_cmd_btn)

    preview_label = Gtk.Label(label="", xalign=0, wrap=True, selectable=True)
    preview_label.set_wrap_mode(Pango.WrapMode.WORD_CHAR)
    preview_label.add_css_class("report-path")
    preview_label.add_css_class("command-preview")

    validation_label = Gtk.Label(label="", xalign=0, wrap=True)
    validation_label.add_css_class("caption")
    validation_label.add_css_class("error")
    validation_label.set_visible(False)

    preview_inner.append(preview_header)
    preview_inner.append(preview_label)
    preview_inner.append(validation_label)
    preview_card.append(preview_inner)
    compat_group.add(preview_card)
    page.add(compat_group)

    toolbar.set_content(page)

    # --- Footer buttons ---
    footer = Gtk.Box(
        orientation=Gtk.Orientation.HORIZONTAL,
        spacing=12,
        margin_top=10,
        margin_bottom=10,
        margin_start=16,
        margin_end=16,
    )
    remove_btn = Gtk.Button(label="Remove from Steam")
    remove_btn.add_css_class("destructive-action")
    remove_btn.set_visible(False)
    spacer = Gtk.Box(hexpand=True)
    cancel_btn = Gtk.Button(label="Cancel")
    save_btn = Gtk.Button(label="Add to Steam")
    save_btn.add_css_class("suggested-action")

    footer.append(remove_btn)
    footer.append(spacer)
    footer.append(cancel_btn)
    footer.append(save_btn)
    toolbar.add_bottom_bar(footer)

    dialog.set_child(toolbar)

    def _current_accounts() -> list[SteamAccount]:
        return state["accounts"]  # type: ignore[return-value]

    def _selected_account() -> SteamAccount | None:
        accs = _current_accounts()
        if not accs:
            return None
        idx = account_row.get_selected()
        if 0 <= idx < len(accs):
            return accs[idx]
        return accs[0]

    def _current_mode() -> str:
        return "play" if mode_row.get_selected() == 0 else "launcher"

    def _current_gamescope_mode() -> str:
        idx = gamescope_row.get_selected()
        return ("auto", "never", "force")[idx] if 0 <= idx <= 2 else "auto"

    def _matching_existing(acc: SteamAccount | None, mode: str) -> ExistingSteamShortcut | None:
        if acc is None:
            return None
        for ex in acc.existing_shortcuts:
            if ex.launch_mode == mode:
                return ex
        return None

    def _populate_account_dropdown(select_index: int = 0) -> None:
        accs = _current_accounts()
        if accs:
            labels = [a.display_label for a in accs]
            account_row.set_model(Gtk.StringList.new(labels))
            account_row.set_selected(min(select_index, len(accs) - 1))
            account_row.set_sensitive(len(accs) > 1)
            account_row.set_subtitle(esc(str(accs[min(select_index, len(accs) - 1)].steam_root)))
        else:
            account_row.set_model(Gtk.StringList.new(["No Steam installation detected"]))
            account_row.set_selected(0)
            account_row.set_sensitive(False)
            account_row.set_subtitle(
                esc("Checked ~/.local/share/Steam, Flatpak Steam, and Snap Steam. Use Browse below.")
            )

    def _refresh_flatpak_perm_ui(acc: SteamAccount | None) -> None:
        if acc is None or acc.install_kind != "flatpak":
            flatpak_perm_row.set_visible(False)
            return
        flatpak_perm_row.set_visible(True)
        perm = state["flatpak_permitted"]
        if perm is True:
            flatpak_perm_icon.set_from_icon_name("emblem-ok-symbolic")
            flatpak_perm_row.set_title("Flatpak Steam Host Permission: Ready")
            flatpak_perm_row.set_subtitle(
                esc("com.valvesoftware.Steam is allowed to talk to org.freedesktop.Flatpak.")
            )
            grant_perm_btn.set_visible(False)
        elif perm is False:
            flatpak_perm_icon.set_from_icon_name("dialog-warning-symbolic")
            flatpak_perm_row.set_title("Flatpak Steam Needs Host Permission")
            flatpak_perm_row.set_subtitle(
                esc(
                    "Flatpak Steam cannot run host Flatpaks until org.freedesktop.Flatpak is allowed "
                    "(click Grant Permission or enable it in Flatseal, then restart Steam)."
                )
            )
            grant_perm_btn.set_visible(True)
            grant_perm_btn.set_sensitive(True)
            grant_perm_btn.set_label("Grant Permission")
        else:
            flatpak_perm_icon.set_from_icon_name("dialog-information-symbolic")
            flatpak_perm_row.set_title("Flatpak Steam Host Permission")
            flatpak_perm_row.set_subtitle(
                esc(
                    "If launching fails from Flatpak Steam, run: "
                    "flatpak override --user --talk-name=org.freedesktop.Flatpak com.valvesoftware.Steam"
                )
            )
            grant_perm_btn.set_visible(True)
            grant_perm_btn.set_sensitive(True)
            grant_perm_btn.set_label("Grant Permission")

    def _refresh_preview(*_args: object) -> None:
        acc = _selected_account()
        mode = _current_mode()
        is_play = mode == "play"

        gamescope_row.set_visible(is_play)
        no_overlay_row.set_visible(is_play)
        run_stale_row.set_visible(is_play)
        extra_row.set_visible(is_play)

        if acc is not None:
            account_row.set_subtitle(esc(str(acc.steam_root)))
        _refresh_flatpak_perm_ui(acc)

        existing = _matching_existing(acc, mode)
        if acc is None:
            existing_row.set_subtitle("Select or browse to a Steam folder first.")
            remove_btn.set_visible(False)
            save_btn.set_label("Add to Steam")
            save_btn.set_sensitive(False)
            preview_label.set_label("No Steam account selected.")
            copy_cmd_btn.set_sensitive(False)
            validation_label.set_visible(False)
            state["last_spec"] = None
            return

        if existing is not None:
            existing_row.set_subtitle(
                esc(
                    f"Already in Steam as {existing.app_name!r} ({acc.shortcuts_path}). "
                    "Updating keeps your existing playtime, collections, and artwork."
                )
            )
            remove_btn.set_visible(True)
            save_btn.set_label("Update Shortcut")
        else:
            exists_note = "existing file" if acc.shortcuts_path.is_file() else "will be created"
            existing_row.set_subtitle(esc(f"Not added yet · {acc.shortcuts_path} ({exists_note})"))
            remove_btn.set_visible(False)
            save_btn.set_label("Add to Steam")

        opts = SteamShortcutOptions(
            app_name=name_row.get_text(),
            launch_mode=mode,
            gamescope_mode=_current_gamescope_mode(),
            no_overlay=no_overlay_row.get_active(),
            run_stale=run_stale_row.get_active(),
            extra_args=extra_row.get_text(),
        )
        spec, err = build_steam_shortcut_spec(
            repo,
            acc,
            opts,
            flatpak_launcher_installed=flatpak_launcher_installed,
            flatpak_bin=flatpak_bin,
        )
        if spec is None:
            state["last_spec"] = None
            validation_label.set_label(err)
            validation_label.set_visible(True)
            save_btn.set_sensitive(False)
            copy_cmd_btn.set_sensitive(False)
            return

        state["last_spec"] = spec
        validation_label.set_visible(False)
        preview_label.set_label(format_manual_command(spec))
        copy_cmd_content.set_label("Copy Command")
        copy_cmd_btn.set_sensitive(True)
        save_btn.set_sensitive(True)

    def _on_name_changed(_entry: Adw.EntryRow) -> None:
        if not state["updating_name"]:
            cur = name_row.get_text().strip()
            state["custom_name_edited"] = cur not in ("", "VIctory-xmem", "Xmemlauncher")
        _refresh_preview()

    def _on_mode_changed(*_args: object) -> None:
        if not state["custom_name_edited"]:
            state["updating_name"] = True
            try:
                acc = _selected_account()
                existing = _matching_existing(acc, _current_mode())
                if existing is not None and existing.app_name:
                    name_row.set_text(existing.app_name)
                else:
                    name_row.set_text("VIctory-xmem" if _current_mode() == "play" else "Xmemlauncher")
            finally:
                state["updating_name"] = False
        _refresh_preview()

    def _on_browse_steam(_btn: Gtk.Button) -> None:
        def _picked(folder: Path) -> None:
            found, err = inspect_steam_root(folder, kind="custom", repo=repo)
            if err or not found:
                validation_label.set_label(err or f"No Steam accounts found in {folder}.")
                validation_label.set_visible(True)
                return
            existing_keys = {(a.steam_root, a.account_id) for a in _current_accounts()}
            accs = _current_accounts()
            first_new_idx = len(accs)
            added_any = False
            for item in found:
                if (item.steam_root, item.account_id) not in existing_keys:
                    accs.append(item)
                    existing_keys.add((item.steam_root, item.account_id))
                    added_any = True
            if not added_any:
                # Select the matching existing entry.
                for idx, item in enumerate(accs):
                    if item.steam_root == found[0].steam_root and item.account_id == found[0].account_id:
                        first_new_idx = idx
                        break
            _populate_account_dropdown(select_index=first_new_idx)
            _refresh_preview()

        choose_folder(
            parent,
            title="Select Steam Folder (containing userdata/)",
            initial_path=str(Path.home()),
            on_selected=_picked,
        )

    def _on_copy_cmd(_btn: Gtk.Button) -> None:
        spec = state["last_spec"]
        if isinstance(spec, SteamShortcutSpec):
            display = Gdk.Display.get_default()
            if display is not None:
                display.get_clipboard().set(format_manual_command(spec))
                copy_cmd_content.set_label("Copied")

    def _on_grant_clicked(_btn: Gtk.Button) -> None:
        grant_perm_btn.set_sensitive(False)
        grant_perm_btn.set_label("Granting…")

        def _done(ok: bool, msg: str) -> None:
            if ok:
                state["flatpak_permitted"] = True
            else:
                validation_label.set_label(msg)
                validation_label.set_visible(True)
            _refresh_flatpak_perm_ui(_selected_account())

        on_grant_flatpak_permission(_done)

    def _on_save_clicked(_btn: Gtk.Button) -> None:
        acc = _selected_account()
        spec = state["last_spec"]
        if acc is None or not isinstance(spec, SteamShortcutSpec):
            return
        on_save(acc, spec)
        dialog.close()

    def _on_remove_clicked(_btn: Gtk.Button) -> None:
        acc = _selected_account()
        if acc is None:
            return
        on_remove(acc, _current_mode())
        dialog.close()

    browse_btn.connect("clicked", _on_browse_steam)
    copy_cmd_btn.connect("clicked", _on_copy_cmd)
    grant_perm_btn.connect("clicked", _on_grant_clicked)
    cancel_btn.connect("clicked", lambda _b: dialog.close())
    save_btn.connect("clicked", _on_save_clicked)
    remove_btn.connect("clicked", _on_remove_clicked)

    account_row.connect("notify::selected", _refresh_preview)
    mode_row.connect("notify::selected", _on_mode_changed)
    gamescope_row.connect("notify::selected", _refresh_preview)
    no_overlay_row.connect("notify::active", _refresh_preview)
    run_stale_row.connect("notify::active", _refresh_preview)
    name_row.connect("changed", _on_name_changed)
    extra_row.connect("changed", _refresh_preview)

    _populate_account_dropdown(select_index=0)
    # Pre-populate shortcut name from existing direct-play entry if already present.
    initial_existing = _matching_existing(_selected_account(), "play")
    if initial_existing is not None and initial_existing.app_name:
        state["updating_name"] = True
        try:
            name_row.set_text(initial_existing.app_name)
        finally:
            state["updating_name"] = False
    _refresh_preview()
    dialog.present(parent)
