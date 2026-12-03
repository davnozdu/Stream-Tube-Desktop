#!/usr/bin/env python3
"""Copy Homebrew's libmpv and every library it needs into the app bundle.

The app looks for Contents/Frameworks/libmpv.2.dylib first, so after this step the
bundle plays video without `brew install mpv`. Dependencies are followed through
absolute Homebrew paths and through @rpath/@loader_path references, install names
are rewritten to @loader_path, and every copied library is re-signed ad hoc
(install_name_tool invalidates the signature Homebrew shipped).

The script fails if anything still points outside the bundle, so a build never
ships an app that only works on a Mac that happens to have Homebrew.
"""

import glob
import os
import shutil
import subprocess
import sys

PREFIXES = ("/opt/homebrew", "/usr/local")
SYSTEM_PREFIXES = ("/usr/lib/", "/System/")


def linked(path):
    out = subprocess.run(
        ["otool", "-L", path], capture_output=True, text=True, check=True
    ).stdout.splitlines()[1:]
    entries = [line.strip().rsplit(" (", 1)[0] for line in out if line.strip()]
    # the first entry of a dylib is its own install name, not a dependency
    return entries[1:]


def is_external(dep):
    return dep.startswith(tuple(p + "/" for p in PREFIXES))


def find_in_homebrew(name):
    """Where Homebrew keeps a library that other Homebrew libraries load by soname."""
    for prefix in PREFIXES:
        for pattern in (
            f"{prefix}/lib/{name}",
            f"{prefix}/opt/*/lib/{name}",
            f"{prefix}/Cellar/*/*/lib/{name}",
        ):
            for hit in sorted(glob.glob(pattern), key=len):
                if os.path.exists(hit):
                    return hit
    return None


def resolve(dep, loader_dir):
    """Absolute path this dependency loads from on this Mac, or None if it is a system lib."""
    if dep.startswith("@loader_path/"):
        path = os.path.join(loader_dir, dep[len("@loader_path/"):])
        return path if os.path.exists(path) else None
    if dep.startswith("@rpath/"):
        return find_in_homebrew(os.path.basename(dep))
    if is_external(dep):
        return dep
    return None


def find_libmpv():
    for prefix in PREFIXES:
        candidate = os.path.join(prefix, "opt/mpv/lib/libmpv.2.dylib")
        if os.path.exists(candidate):
            return candidate
    sys.exit("libmpv.2.dylib not found: brew install mpv")


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: bundle-mpv.py '/path/Stream Tube.app'")
    app = os.path.abspath(sys.argv[1])
    frameworks = os.path.join(app, "Contents", "Frameworks")
    os.makedirs(frameworks, exist_ok=True)

    copied = {}

    def copy_library(path):
        name = os.path.basename(path)
        if name in copied:
            return
        source = os.path.realpath(path)
        if not os.path.exists(source):
            sys.exit(f"dependency is missing on this Mac: {path}")
        target = os.path.join(frameworks, name)
        shutil.copyfile(source, target)
        os.chmod(target, 0o755)
        copied[name] = target
        for dep in linked(target):
            dep_path = resolve(dep, frameworks)
            if dep_path:
                copy_library(dep_path)

    copy_library(find_libmpv())

    for name, target in copied.items():
        subprocess.run(
            ["install_name_tool", "-id", f"@rpath/{name}", target], check=True
        )
        for dep in linked(target):
            dep_path = resolve(dep, frameworks)
            if dep_path:
                subprocess.run(
                    [
                        "install_name_tool",
                        "-change",
                        dep,
                        f"@loader_path/{os.path.basename(dep_path)}",
                        target,
                    ],
                    check=True,
                )

    for target in copied.values():
        subprocess.run(
            ["codesign", "--force", "--sign", "-", target],
            check=True,
            capture_output=True,
        )

    leftovers = []
    for name, target in copied.items():
        for dep in linked(target):
            if dep.startswith("@loader_path/"):
                if not os.path.exists(os.path.join(frameworks, dep[len("@loader_path/"):])):
                    leftovers.append(f"{name} -> {dep}")
            elif not dep.startswith(SYSTEM_PREFIXES) and not dep.startswith("/usr/lib/"):
                leftovers.append(f"{name} -> {dep}")
    if leftovers:
        sys.exit("unresolved dependencies after bundling:\n  " + "\n  ".join(leftovers))

    total = sum(os.path.getsize(p) for p in copied.values()) / 1024 / 1024
    print(f"bundled {len(copied)} libraries ({total:.0f} MB) into Contents/Frameworks")


if __name__ == "__main__":
    main()
