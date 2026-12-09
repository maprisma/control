#!/usr/bin/env python3
"""The Maprisma Control AppImage: dist/Maprisma-Control-<version>-x86_64.AppImage and its SHA-256.

Builds the release binaries (cargo build --release), then lays out an AppDir: binaries in usr/bin,
icons in usr/share/icons/hicolor/scalable/apps, LICENSE in usr/share/LICENSE, and at the
top a standalone desktop entry, the icon, .DirIcon and an AppRun that starts maprisma-applet (with --window when started without arguments).
appimagetool and its runtime are pinned, checked files (no download while building):

    packaging/build-appimage.py [--tool <appimagetool>] [--runtime <runtime-x86_64>] [--no-build]

defaults ~/Applications/appimagetool-1.9.1-x86_64.AppImage and
~/Applications/appimage-runtime-20251108-x86_64 (AppImage/type2-runtime release 20251108).
Never runs install.sh and writes nothing outside the project.

The AppDir top (desktop entry, icon, .DirIcon, AppRun), appimagetool and the checksum are done by
packaging/appimage.py, a byte-identical copy of maprisma-kit-rs tools/appimage.py (never edit it here:
the kit's tools/check-appimage.py compares the copies, `--write` refreshes them); this script builds
the binaries and lays out usr/. The one-line `--window` default of the AppRun (WINDOW = True) is not
the shared apprun()'s layout, so that AppRun text stays here.
"""
import argparse
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.dont_write_bytecode = True  # no packaging/__pycache__ from the import below
import appimage  # noqa: E402  (packaging/appimage.py)

DISPLAY = 'Maprisma Control'
FILE = 'Maprisma-Control'
STEM = 'io.github.ubruckhaus.CosmicMaprisma'
COMMENT = 'Start, stop and test Maprisma'
GUI = 'maprisma-applet'
BINARIES = ['maprisma-applet', 'maprisma-control-tray']
# Copied to usr/share/<GUI>/scripts, so exe/../share/<GUI>/scripts finds them inside the AppImage.
SCRIPTS = []
# Applet-first: without arguments the AppImage starts the standalone --window.
WINDOW = True
ICON_SOURCE = 'data/icons/io.github.ubruckhaus.CosmicMaprisma-symbolic.svg'


def apprun() -> str:
    if not WINDOW:
        return appimage.apprun(f'usr/bin/{GUI}', env_paths=True)
    start = f'"$here/usr/bin/{GUI}"'
    lines = ['#!/bin/sh',
             'here="$(dirname "$(readlink -f "$0")")"',
             'export PATH="$here/usr/bin:$PATH"',
             'export XDG_DATA_DIRS="$here/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"',
             f'if [ "$#" -eq 0 ]; then exec {start} --window; fi',
             f'exec {start} "$@"']
    return '\n'.join(lines) + '\n'


def desktop() -> str:
    exec_line = f'{GUI} --window' if WINDOW else GUI
    return ('[Desktop Entry]\nType=Application\n'
            f'Name={DISPLAY}\nComment={COMMENT}\nExec={exec_line}\nIcon={STEM}\n'
            'Terminal=false\nCategories=Utility;\n')


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--tool', type=Path, help='appimagetool (default: the pinned, checked one)')
    parser.add_argument('--runtime', type=Path, help='type2 runtime (default: the pinned, checked one)')
    parser.add_argument('--no-build', action='store_true', help='use the binaries already in target/release')
    args = parser.parse_args()
    ver = tomllib.loads((ROOT / 'Cargo.toml').read_text())['package']['version']
    try:
        tool, runtime = appimage.tools(args.tool, args.runtime)
    except appimage.AppImageError as error:
        sys.exit(f'Error: {error}')
    if not args.no_build:
        subprocess.run(['cargo', 'build', '--release'], cwd=ROOT, check=True)
    release = ROOT / 'target/release'
    for name in BINARIES:
        if not (release / name).is_file():
            sys.exit(f'{release / name} is missing')
    dist = ROOT / 'dist'
    dist.mkdir(exist_ok=True)
    out = dist / f'{FILE}-{ver}-x86_64.AppImage'
    with tempfile.TemporaryDirectory(prefix='appimage-usr-', dir=dist) as temp:
        usr = Path(temp) / 'usr'
        bindir = usr / 'bin'
        bindir.mkdir(parents=True)
        for name in BINARIES:
            shutil.copy2(release / name, bindir / name)
            (bindir / name).chmod(0o755)
        if SCRIPTS:
            scripts = usr / f'share/{GUI}/scripts'
            scripts.mkdir(parents=True)
            for name, mode in SCRIPTS:
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
                (scripts / name).chmod(mode)
        icons = usr / 'share/icons/hicolor/scalable/apps'
        icons.mkdir(parents=True)
        for svg in sorted((ROOT / 'data/icons').glob('*.svg')):
            shutil.copy2(svg, icons / svg.name)
        shutil.copy2(ROOT / ICON_SOURCE, icons / f'{STEM}.svg')
        apps = usr / 'share/applications'
        apps.mkdir(parents=True)
        (apps / f'{STEM}.desktop').write_text(desktop())
        try:
            digest = appimage.build(out=out, desktop=apps / f'{STEM}.desktop', icon=icons / f'{STEM}.svg',
                                    apprun=apprun(), usr=usr, license_file=ROOT / 'LICENSE',
                                    tool=tool, runtime=runtime)
        except appimage.AppImageError as error:
            sys.exit(f'Error: {error}')
    print(f'\n{out}\nsha256 {digest}')


if __name__ == '__main__':
    main()
