#!/usr/bin/env python3
"""Find the released file of a program that fits this machine, check it, and unpack it.

It reads the files that cargo-dist puts on a GitHub release: PROGRAM-TARGET.tar.gz,
sha256.sum, sha256.sum.minisig, and TARGET-dist-manifest.json.

Shared task of the standardizing-dev-scripts kit. Change it there, then run kit.py sync.
"""

import argparse
import base64
import binascii
import hashlib
import json
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import urllib.error
import urllib.request
from pathlib import Path
from urllib.parse import urlsplit

EXIT_FAILURE = 1
CHECKSUMS_FILE = "sha256.sum"
SIGNATURE_FILE = "sha256.sum.minisig"
VERSION = re.compile(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?")
CHECKSUM_LINE = re.compile(r"([0-9a-f]{64}) [ *](\S+)")
MAX_BYTES = 1 << 30
DOWNLOAD_TIMEOUT_SECONDS = 900

FIELD = 2**255 - 19
ORDER = 2**252 + 27742317777372353535851937790883648493
CURVE_D = -121665 * pow(121666, -1, FIELD) % FIELD
SQRT_MINUS_ONE = pow(2, (FIELD - 1) // 4, FIELD)


class Stop(Exception):
    pass


def say(tag, text):
    sys.stderr.write(f"[{tag}] {text}\n")


def add_points(left, right):
    a = (left[1] - left[0]) * (right[1] - right[0]) % FIELD
    b = (left[1] + left[0]) * (right[1] + right[0]) % FIELD
    c = 2 * left[3] * right[3] * CURVE_D % FIELD
    d = 2 * left[2] * right[2] % FIELD
    e, f, g, h = b - a, d - c, d + c, b + a
    return e * f % FIELD, g * h % FIELD, f * g % FIELD, e * h % FIELD


def multiply_point(factor, point):
    product_point = (0, 1, 1, 0)
    while factor:
        if factor & 1:
            product_point = add_points(product_point, point)
        point = add_points(point, point)
        factor >>= 1
    return product_point


def same_point(left, right):
    return not (
        (left[0] * right[2] - right[0] * left[2]) % FIELD
        or (left[1] * right[2] - right[1] * left[2]) % FIELD
    )


def read_point(encoded_point):
    encoded_number = int.from_bytes(encoded_point, "little")
    sign, y = encoded_number >> 255, encoded_number & (2**255 - 1)
    if y >= FIELD:
        return None
    x_squared = (y * y - 1) * pow(CURVE_D * y * y + 1, -1, FIELD) % FIELD
    x = pow(x_squared, (FIELD + 3) // 8, FIELD)
    if (x * x - x_squared) % FIELD:
        x = x * SQRT_MINUS_ONE % FIELD
    if (x * x - x_squared) % FIELD or (x == 0 and sign):
        return None
    if x & 1 != sign:
        x = FIELD - x
    return x, y, 1, x * y % FIELD


BASE = read_point((4 * pow(5, -1, FIELD) % FIELD).to_bytes(32, "little"))


def ed25519_accepts(public_key, message, signature):
    """Check a signature as RFC 8032, section 5.1.7 says."""
    key, commitment = read_point(public_key), read_point(signature[:32])
    factor = int.from_bytes(signature[32:], "little")
    if key is None or commitment is None or factor >= ORDER:
        return False
    digest = hashlib.sha512(signature[:32] + public_key + message).digest()
    challenge = int.from_bytes(digest, "little") % ORDER
    right_side = add_points(commitment, multiply_point(challenge, key))
    return same_point(multiply_point(factor, BASE), right_side)


def decode_line(line, size):
    try:
        decoded_bytes = base64.b64decode(line, validate=True)
    except (binascii.Error, ValueError):
        decoded_bytes = b""
    if len(decoded_bytes) != size:
        raise Stop("a minisign key or signature is not in the form minisign writes")
    return decoded_bytes


def signature_fits(key_text, message, signature_text):
    key_lines, signature_lines = key_text.splitlines(), signature_text.splitlines()
    comment_prefix = "trusted comment: "
    if len(key_lines) < 2 or len(signature_lines) < 4 or not signature_lines[2].startswith(comment_prefix):
        raise Stop("a minisign key or signature is not in the form minisign writes")
    key = decode_line(key_lines[1], 42)
    signature_blob, comment_signature = decode_line(signature_lines[1], 74), decode_line(signature_lines[3], 64)
    if signature_blob[:2] not in (b"ED", b"Ed") or signature_blob[2:10] != key[2:10]:
        return False
    if signature_blob[:2] == b"ED":
        message = hashlib.blake2b(message).digest()
    signed_comment = signature_blob[10:] + signature_lines[2][len(comment_prefix) :].encode()
    return ed25519_accepts(key[10:], message, signature_blob[10:]) and ed25519_accepts(
        key[10:], signed_comment, comment_signature
    )


def check_address(url):
    parts = urlsplit(url)
    is_local = parts.scheme == "http" and parts.hostname in ("127.0.0.1", "::1")
    if parts.scheme != "https" and not is_local:
        raise Stop(f"{url} is no https address")


def download_with_curl(url, destination):
    command = ["curl", "--fail", "--location", "--silent", "--show-error"]
    command += ["--proto-redir", "=https,http" if url.startswith("http:") else "=https"]
    command += ["--retry", "3", "--connect-timeout", "20", "--max-time", str(DOWNLOAD_TIMEOUT_SECONDS)]
    command += ["--max-filesize", str(MAX_BYTES), "--output", str(destination)]
    command += ["--write-out", "%{http_code} %{url_effective}", "--", url]
    completed = subprocess.run(
        command, capture_output=True, text=True, stdin=subprocess.DEVNULL, check=False
    )
    status, _, landed_url = completed.stdout.partition(" ")
    if status == "404":
        return None
    if completed.returncode:
        raise Stop(f"could not download {url}: {completed.stderr.strip()}")
    return landed_url


def download_with_python(url, destination):
    try:
        with (
            urllib.request.urlopen(url, timeout=60) as http_response,
            destination.open("wb") as stream,
        ):
            shutil.copyfileobj(http_response, stream)
            return http_response.geturl()
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return None
        raise Stop(f"could not download {url}: {error}") from None
    except OSError as error:
        raise Stop(f"could not download {url}: {error}") from None


def download(url, destination):
    """Save url as target and return the address it landed on, or None for a 404."""
    check_address(url)
    fetch_url = download_with_curl if shutil.which("curl") else download_with_python
    landed_url = fetch_url(url, destination)
    if landed_url is None:
        destination.unlink(missing_ok=True)
    return landed_url


def listed_checksums(text):
    matches = (CHECKSUM_LINE.fullmatch(line.strip()) for line in text.splitlines())
    return {match[2]: match[1] for match in matches if match}


def latest_version(releases, folder):
    landed_url = download(f"{releases}/latest", folder / "latest.html")
    found = VERSION.fullmatch((landed_url or "").rpartition("/v")[2])
    if not found:
        raise Stop(f"{releases} names no latest release")
    return found[0]


def needed_glibc(releases, version, target, folder):
    manifest_path = folder / "manifest.json"
    manifest_url = f"{releases}/download/v{version}/{target}-dist-manifest.json"
    if download(manifest_url, manifest_path) is None:
        return None
    try:
        systems = json.loads(manifest_path.read_text(encoding="utf-8"))["systems"].values()
        glibc_versions = [
            system["build_environment"]["linux"]["glibc_version"] for system in systems
        ]
        return max((int(glibc_version["major"]), int(glibc_version["series"])) for glibc_version in glibc_versions)
    except (ValueError, KeyError, TypeError, AttributeError):
        return None


def runs_here(options, version, target, folder):
    if not target.endswith("-linux-gnu"):
        return True
    needed_version = needed_glibc(options.releases, version, target, folder)
    machine_version = tuple(int(part) for part in re.findall(r"\d+", options.glibc)[:2])
    if needed_version is None or not machine_version:
        return False
    if machine_version < needed_version:
        say("INFO", f"{target} needs glibc {needed_version[0]}.{needed_version[1]}, so it is left out")
    return machine_version >= needed_version


def find(options, folder):
    checksums_path = folder / CHECKSUMS_FILE
    version = options.version
    download_url = f"{options.releases}/download"
    if not version or download(f"{download_url}/v{version}/{CHECKSUMS_FILE}", checksums_path) is None:
        version = latest_version(options.releases, folder)
        if download(f"{download_url}/v{version}/{CHECKSUMS_FILE}", checksums_path) is None:
            raise Stop(f"release {version} has no {CHECKSUMS_FILE}")
    checksums = listed_checksums(checksums_path.read_text(encoding="utf-8"))
    for target in options.target:
        is_listed = f"{options.program}-{target}.tar.gz" in checksums
        if is_listed and runs_here(options, version, target, folder):
            print(version, target)
            return
    raise Stop(
        f"release {version} has no file for {' or '.join(options.target)} that runs here"
    )


def check_signature(key_file, folder):
    message = (folder / CHECKSUMS_FILE).read_bytes()
    text = (folder / SIGNATURE_FILE).read_text(encoding="utf-8")
    if not signature_fits(key_file.read_text(encoding="utf-8"), message, text):
        raise Stop(f"the signature of {CHECKSUMS_FILE} does not fit {key_file}")


def unpack_program(archive, member, target):
    with tarfile.open(archive, "r:gz") as tar_archive:
        try:
            tar_member = tar_archive.getmember(member)
        except KeyError:
            tar_member = None
        source = tar_archive.extractfile(tar_member) if tar_member and tar_member.isfile() else None
        if source is None:
            raise Stop(f"{archive.name} holds no {member}")
        with source, target.open("wb") as stream:
            shutil.copyfileobj(source, stream)
    target.chmod(0o755)


def get(options, folder):
    target = options.target[0]
    name = f"{options.program}-{target}"
    archive = f"{name}.tar.gz"
    download_url = f"{options.releases}/download/v{options.version}"
    for file_name in (CHECKSUMS_FILE, SIGNATURE_FILE, archive):
        say("INFO", f"downloading {file_name}")
        if download(f"{download_url}/{file_name}", folder / file_name) is None:
            raise Stop(f"release {options.version} has no {file_name}")
    check_signature(options.public_key, folder)
    checksums = listed_checksums((folder / CHECKSUMS_FILE).read_text(encoding="utf-8"))
    with (folder / archive).open("rb") as file:
        computed_checksum = hashlib.file_digest(file, "sha256").hexdigest()
    if checksums.get(archive) != computed_checksum:
        raise Stop(f"the checksum of {archive} is not the one that {CHECKSUMS_FILE} lists")
    say("SUCCESS", f"the signature and the checksum of {archive} are right")
    program_path = options.folder / options.program
    unpack_program(folder / archive, f"{name}/{options.program}", program_path)
    print(program_path)


def main():
    parser = argparse.ArgumentParser(description=__doc__.partition("\n")[0])
    parser.add_argument("action", choices=("find", "get"))
    parser.add_argument("--releases", required=True, help="https://.../releases")
    parser.add_argument("--program", required=True)
    parser.add_argument(
        "--version", default="", help="find takes the latest without it"
    )
    parser.add_argument("--target", action="append", required=True, help="best first")
    parser.add_argument("--glibc", default="", help="find: the glibc of this machine")
    parser.add_argument("--public-key", type=Path, help="get: the minisign public key")
    parser.add_argument("--folder", type=Path, help="get: where the program goes")
    options = parser.parse_args()
    if options.action == "get" and not (
        options.version and options.public_key and options.folder
    ):
        parser.error("get needs --version, --public-key, and --folder")
    if options.version and not VERSION.fullmatch(options.version):
        parser.error(f"{options.version} is no version")
    options.releases = options.releases.rstrip("/")
    with tempfile.TemporaryDirectory(prefix="fetch-release.") as folder:
        {"find": find, "get": get}[options.action](options, Path(folder))
    return 0


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    try:
        raise SystemExit(main())
    except (Stop, OSError, tarfile.TarError) as problem:
        say("FAILED", str(problem))
        raise SystemExit(EXIT_FAILURE) from None
    except KeyboardInterrupt:
        raise SystemExit(130) from None
