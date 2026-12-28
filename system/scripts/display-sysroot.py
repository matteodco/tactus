#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Build a minimal link-time sysroot for cross-compiling tactus-display.

tactus-display links against four shared libraries of the target board:
libinput (touch), xkbcommon (keys), fontconfig (fonts) and libudev (devices).
This script downloads those Debian packages and their library dependencies
straight from a Debian mirror, unpacks only the shared objects, and writes
pkg-config files pointing at them. No board, root, `ar` or `dpkg` needed:
only Python 3 and network access.

Usage: display-sysroot.py --arch arm64 --out DIR [--suite trixie] [--mirror URL]
"""

import argparse
import io
import lzma
import os
import re
import shutil
import sys
import tarfile
import urllib.request

ROOT_PACKAGES = ["libinput10", "libxkbcommon0", "libfontconfig1", "libudev1"]
# Libraries the link resolves itself (glibc, libgcc) or never needs.
SKIP = {"libc6", "libgcc-s1", "libstdc++6", "libselinux1", "libsystemd0"}
# pkg-config name -> library the -l flag points at.
PC_FILES = {
    "libinput": "input",
    "xkbcommon": "xkbcommon",
    "fontconfig": "fontconfig",
    "libudev": "udev",
}
TRIPLETS = {
    "arm64": "aarch64-linux-gnu",
    "armhf": "arm-linux-gnueabihf",
    "amd64": "x86_64-linux-gnu",
}


def fetch(url):
    req = urllib.request.Request(url, headers={"User-Agent": "tactus-display-sysroot"})
    with urllib.request.urlopen(req, timeout=60) as resp:
        return resp.read()


def parse_packages(text):
    """Return {package: {"Filename": ..., "Depends": ...}} from a Packages index."""
    index = {}
    for stanza in text.split("\n\n"):
        fields = {}
        for line in stanza.splitlines():
            if line[:1] in (" ", "\t") or ":" not in line:
                continue
            key, _, value = line.partition(":")
            fields[key] = value.strip()
        name = fields.get("Package")
        if name and "Filename" in fields:
            index[name] = fields
    # Virtual packages (e.g. libpng16-16 provided by libpng16-16t64).
    provides = {}
    for name, fields in index.items():
        for item in fields.get("Provides", "").split(","):
            virt = item.strip().split(" ")[0]
            if virt:
                provides.setdefault(virt, name)
    return index, provides


def resolve(index, provides):
    """Root packages plus their library dependencies, first alternative only."""
    wanted, queue = [], list(ROOT_PACKAGES)
    while queue:
        name = queue.pop(0)
        name = name if name in index else provides.get(name, name)
        if name in SKIP or name in wanted:
            continue
        if name not in index:
            sys.exit(f"error: package '{name}' not found in the index")
        wanted.append(name)
        for dep in index[name].get("Depends", "").split(","):
            first = dep.split("|")[0].strip().split(" ")[0].split(":")[0]
            if first.startswith(("lib", "zlib")):
                queue.append(first)
    return wanted


def deb_data_tar(deb):
    """Return the data.tar.* member of a .deb (an `ar` archive)."""
    if not deb.startswith(b"!<arch>\n"):
        raise ValueError("not a .deb archive")
    pos = 8
    while pos + 60 <= len(deb):
        header = deb[pos : pos + 60]
        name = header[:16].decode().strip().rstrip("/")
        size = int(header[48:58].decode().strip())
        body = deb[pos + 60 : pos + 60 + size]
        if name.startswith("data.tar"):
            return name, body
        pos += 60 + size + (size % 2)
    raise ValueError("no data.tar member")


def extract_libs(deb, triplet, libdir):
    """Copy lib*.so* (files and symlinks) for `triplet` into libdir."""
    name, body = deb_data_tar(deb)
    if name.endswith(".zst"):
        sys.exit(f"error: {name} is zstd-compressed; Python cannot read it without extra modules")
    mode = "r:xz" if name.endswith(".xz") else "r:gz" if name.endswith(".gz") else "r:"
    pattern = re.compile(rf"^\.?/?(usr/)?lib/{re.escape(triplet)}/(lib[^/]*\.so[^/]*)$")
    with tarfile.open(fileobj=io.BytesIO(body), mode=mode) as tar:
        for member in tar.getmembers():
            match = pattern.match(member.name)
            if not match:
                continue
            dest = os.path.join(libdir, match.group(2))
            if os.path.lexists(dest):
                os.remove(dest)
            if member.issym():
                os.symlink(os.path.basename(member.linkname), dest)
            elif member.isfile():
                with tar.extractfile(member) as src, open(dest, "wb") as out:
                    shutil.copyfileobj(src, out)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--arch", required=True, choices=sorted(TRIPLETS))
    parser.add_argument("--out", required=True, help="sysroot directory to create")
    parser.add_argument("--suite", default="trixie", help="Debian suite (default: trixie)")
    parser.add_argument("--mirror", default="https://deb.debian.org/debian")
    args = parser.parse_args()

    triplet = TRIPLETS[args.arch]
    out = os.path.abspath(args.out)
    libdir, pcdir = os.path.join(out, "lib"), os.path.join(out, "pc")
    os.makedirs(libdir, exist_ok=True)
    os.makedirs(pcdir, exist_ok=True)

    index_url = f"{args.mirror}/dists/{args.suite}/main/binary-{args.arch}/Packages.xz"
    print(f"[display-sysroot] reading {index_url}")
    index, provides = parse_packages(lzma.decompress(fetch(index_url)).decode("utf-8", "replace"))
    packages = resolve(index, provides)

    versions = {}
    for name in packages:
        fields = index[name]
        print(f"[display-sysroot] {name} {fields.get('Version', '')}")
        extract_libs(fetch(f"{args.mirror}/{fields['Filename']}"), triplet, libdir)
        versions[name] = fields.get("Version", "0").split(":")[-1].split("-")[0].split("+")[0]

    # Runtime packages ship only the versioned soname: add the unversioned link name.
    for lib in PC_FILES.values():
        sonames = sorted(f for f in os.listdir(libdir) if re.fullmatch(rf"lib{lib}\.so\.\d+", f))
        if not sonames:
            sys.exit(f"error: lib{lib}.so.N missing after extraction")
        link = os.path.join(libdir, f"lib{lib}.so")
        if os.path.lexists(link):
            os.remove(link)
        os.symlink(sonames[0], link)

    pkg_of = {"input": "libinput10", "xkbcommon": "libxkbcommon0",
              "fontconfig": "libfontconfig1", "udev": "libudev1"}
    for pc, lib in PC_FILES.items():
        with open(os.path.join(pcdir, f"{pc}.pc"), "w") as f:
            f.write(
                f"libdir={libdir}\n"
                f"Name: {pc}\n"
                f"Description: {pc} for {args.arch} (Debian {args.suite}, link only)\n"
                f"Version: {versions.get(pkg_of[lib], '0')}\n"
                f"Libs: -L${{libdir}} -l{lib}\n"
                "Cflags:\n"
            )
    with open(os.path.join(out, "SUITE"), "w") as f:
        f.write(f"{args.suite} {args.arch}\n")
    print(f"[display-sysroot] done: {out}")


if __name__ == "__main__":
    main()
