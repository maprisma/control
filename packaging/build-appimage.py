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
"""
import argparse
import hashlib
import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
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
TOOL = Path.home() / 'Applications/appimagetool-1.9.1-x86_64.AppImage'
TOOL_SHA = 'ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0'
RUNTIME = Path.home() / 'Applications/appimage-runtime-20251108-x86_64'
RUNTIME_SHA = '2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d'


def apprun() -> str:
    start = f'"$here/usr/bin/{GUI}"'
    lines = ['#!/bin/sh',
             'here="$(dirname "$(readlink -f "$0")")"',
             'export PATH="$here/usr/bin:$PATH"',
             'export XDG_DATA_DIRS="$here/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"']
    if WINDOW:
        lines.append(f'if [ "$#" -eq 0 ]; then exec {start} --window; fi')
    lines.append(f'exec {start} "$@"')
    return '\n'.join(lines) + '\n'


def desktop() -> str:
    exec_line = f'{GUI} --window' if WINDOW else GUI
    return ('[Desktop Entry]\nType=Application\n'
            f'Name={DISPLAY}\nComment={COMMENT}\nExec={exec_line}\nIcon={STEM}\n'
            'Terminal=false\nCategories=Utility;\n')


def checked(path: Path, sha: str) -> Path:
    if not path.is_file():
        sys.exit(f'{path} is missing')
    if hashlib.sha256(path.read_bytes()).hexdigest() != sha:
        sys.exit(f'{path} is not the pinned file (SHA-256 differs)')
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--tool', type=Path, default=TOOL)
    parser.add_argument('--runtime', type=Path, default=RUNTIME)
    parser.add_argument('--no-build', action='store_true', help='use the binaries already in target/release')
    args = parser.parse_args()
    ver = tomllib.loads((ROOT / 'Cargo.toml').read_text())['package']['version']
    tool = checked(args.tool, TOOL_SHA) if args.tool == TOOL else args.tool
    runtime = checked(args.runtime, RUNTIME_SHA) if args.runtime == RUNTIME else args.runtime
    if not args.no_build:
        subprocess.run(['cargo', 'build', '--release'], cwd=ROOT, check=True)
    release = ROOT / 'target/release'
    for name in BINARIES:
        if not (release / name).is_file():
            sys.exit(f'{release / name} is missing')
    dist = ROOT / 'dist'
    dist.mkdir(exist_ok=True)
    out = dist / f'{FILE}-{ver}-x86_64.AppImage'
    with tempfile.TemporaryDirectory(prefix='appimage-', dir=dist) as temp:
        appdir = Path(temp) / f'{FILE.replace("-", "")}.AppDir'
        bindir = appdir / 'usr/bin'
        bindir.mkdir(parents=True)
        for name in BINARIES:
            shutil.copy2(release / name, bindir / name)
            (bindir / name).chmod(0o755)
        if SCRIPTS:
            scripts = appdir / f'usr/share/{GUI}/scripts'
            scripts.mkdir(parents=True)
            for name, mode in SCRIPTS:
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
                (scripts / name).chmod(mode)
        icons = appdir / 'usr/share/icons/hicolor/scalable/apps'
        icons.mkdir(parents=True)
        for svg in sorted((ROOT / 'data/icons').glob('*.svg')):
            shutil.copy2(svg, icons / svg.name)
        shutil.copy2(ROOT / ICON_SOURCE, icons / f'{STEM}.svg')
        shutil.copy2(ROOT / 'LICENSE', appdir / 'usr/share/LICENSE')
        apps = appdir / 'usr/share/applications'
        apps.mkdir(parents=True)
        (apps / f'{STEM}.desktop').write_text(desktop())
        (appdir / f'{STEM}.desktop').write_text(desktop())
        shutil.copy2(ROOT / ICON_SOURCE, appdir / f'{STEM}.svg')
        (appdir / '.DirIcon').symlink_to(f'{STEM}.svg')
        (appdir / 'AppRun').write_text(apprun())
        (appdir / 'AppRun').chmod(0o755)
        out.unlink(missing_ok=True)
        env = {**os.environ, 'ARCH': 'x86_64', 'APPIMAGE_EXTRACT_AND_RUN': '1'}
        subprocess.run([str(tool), '--runtime-file', str(runtime), str(appdir), str(out)],
                       env=env, check=True)
    digest = hashlib.sha256(out.read_bytes()).hexdigest()
    (dist / f'{out.name}.sha256').write_text(f'{digest}  {out.name}\n')
    print(f'\n{out}\nsha256 {digest}')


if __name__ == '__main__':
    main()
