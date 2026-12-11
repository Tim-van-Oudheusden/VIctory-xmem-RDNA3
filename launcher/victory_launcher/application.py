"""Adw.Application bootstrap for Xmemlauncher (following Dailies conventions)."""

from __future__ import annotations

import logging
import os
import signal
import sys
from collections.abc import Sequence

from victory_launcher import config
from victory_launcher.core.cli import (
    is_direct_play_invocation,
    is_stop_invocation,
    run_direct_play,
    run_headless_stop,
)


def _create_application():
    import gi

    gi.require_version("Gtk", "4.0")
    gi.require_version("Adw", "1")

    from gi.repository import Adw, Gio, GLib

    class VictoryLauncherApplication(Adw.Application):
        """Single-window GNOME/Libadwaita desktop launcher for VIctory-xmem."""

        def __init__(self) -> None:
            super().__init__(
                application_id=config.APP_ID,
                flags=Gio.ApplicationFlags.DEFAULT_FLAGS,
                resource_base_path=config.PREFIX,
            )
            self._smoke = False
            self._initial_repo = ""
            self.add_main_option(
                "play",
                ord("p"),
                GLib.OptionFlags.NONE,
                GLib.OptionArg.NONE,
                "Immediately boot the game without opening the launcher window",
                None,
            )
            self.add_main_option(
                "steam",
                0,
                GLib.OptionFlags.NONE,
                GLib.OptionArg.NONE,
                "With --play, use Steam shortcut mode (auto-skips nested Gamescope in Gaming Mode)",
                None,
            )
            self.add_main_option(
                "run-stale",
                0,
                GLib.OptionFlags.NONE,
                GLib.OptionArg.NONE,
                "With --play, start an older victory.exe build (RUN_STALE=1)",
                None,
            )
            self.add_main_option(
                "no-gamescope",
                0,
                GLib.OptionFlags.NONE,
                GLib.OptionArg.NONE,
                "With --play, bypass saved Gamescope wrapper settings",
                None,
            )
            self.add_main_option(
                "gamescope",
                0,
                GLib.OptionFlags.NONE,
                GLib.OptionArg.NONE,
                "With --play, force saved Gamescope wrapper even inside Steam Gaming Mode",
                None,
            )
            self.add_main_option(
                "no-overlay",
                0,
                GLib.OptionFlags.NONE,
                GLib.OptionArg.NONE,
                "With --play, disable the Steam Vulkan overlay layer",
                None,
            )
            self.add_main_option(
                "stop",
                0,
                GLib.OptionFlags.NONE,
                GLib.OptionArg.NONE,
                "Stop active VIctory game sessions without opening the launcher window",
                None,
            )
            self.add_main_option(
                "repo",
                0,
                GLib.OptionFlags.NONE,
                GLib.OptionArg.STRING,
                "Override the saved VIctory-xmem repository folder",
                "PATH",
            )
            self.add_main_option(
                "dry-run",
                0,
                GLib.OptionFlags.NONE,
                GLib.OptionArg.NONE,
                "With --play, print the resolved host command and exit",
                None,
            )
            self.add_main_option(
                "smoke",
                0,
                GLib.OptionFlags.HIDDEN,
                GLib.OptionArg.NONE,
                "Map window briefly and exit (for packaging verification)",
                None,
            )

        def do_handle_local_options(self, options: GLib.VariantDict) -> int:
            self._smoke = options.contains("smoke")
            repo_val = options.lookup_value("repo", GLib.VariantType.new("s"))
            if repo_val is not None:
                self._initial_repo = repo_val.get_string().strip()
            return -1

        def do_startup(self) -> None:
            Adw.Application.do_startup(self)
            self._add_actions()

        def _load_state_settings(self) -> Gio.Settings | None:
            schema_id = f"{config.APP_ID}.State"
            source = Gio.SettingsSchemaSource.get_default()
            if source is not None and source.lookup(schema_id, True) is not None:
                return Gio.Settings.new(schema_id)
            return None

        def do_activate(self) -> None:
            win = self.props.active_window
            if win is None:
                from victory_launcher.ui.window import VictoryLauncherWindow

                win = VictoryLauncherWindow(
                    application=self,
                    state=self._load_state_settings(),
                    initial_repo=self._initial_repo,
                )
                win.connect("map", self._on_first_map)
            win.present()

        def _on_first_map(self, window: Adw.ApplicationWindow) -> None:
            window.disconnect_by_func(self._on_first_map)
            if self._smoke:
                GLib.timeout_add(400, self.quit)
                return
            window.start_background_services()  # type: ignore[attr-defined]

        def _add_actions(self) -> None:
            for name, cb, accels in (
                ("quit", self.quit, ["<Control>q"]),
                ("about", self._show_about, []),
            ):
                action = Gio.SimpleAction(name=name)
                action.connect("activate", lambda _a, _p, fn=cb: fn())
                self.add_action(action)
                if accels:
                    self.set_accels_for_action(f"app.{name}", accels)

            self.set_accels_for_action("win.refresh", ["<Control>r"])
            self.set_accels_for_action("win.check-updates", ["<Control>u"])
            self.set_accels_for_action("win.toggle-play", ["<Control>p"])
            self.set_accels_for_action("win.save-settings", ["<Control>s"])
            self.set_accels_for_action("win.search-settings", ["<Control>f"])

        def _show_about(self) -> None:
            about = Adw.AboutDialog.new_from_appdata(
                f"{config.PREFIX}/{config.APP_ID}.metainfo.xml",
                config.VERSION,
            )
            about.set_developers(["Tim van Oudheusden https://github.com/Tim-van-Oudheusden"])
            about.set_designers(["Tim van Oudheusden https://github.com/Tim-van-Oudheusden"])
            about.set_copyright("© 2026 VIctory-xmem contributors")
            about.present(self.props.active_window)

    if config.GRESOURCE_PATH.is_file():
        Gio.resources_register(Gio.Resource.load(str(config.GRESOURCE_PATH)))
    return VictoryLauncherApplication()


def main(argv: Sequence[str] | None = None) -> int:
    signal.signal(signal.SIGINT, signal.SIG_DFL)
    args = list(sys.argv if argv is None else argv)
    if is_direct_play_invocation(args[1:]):
        return run_direct_play(args[1:])
    if is_stop_invocation(args[1:]):
        return run_headless_stop(args[1:])

    logging.basicConfig(
        format="%(name)s: %(message)s",
        level=logging.DEBUG if os.environ.get("G_MESSAGES_DEBUG") else logging.WARNING,
    )
    return _create_application().run(args)
