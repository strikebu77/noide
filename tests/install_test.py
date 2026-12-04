"""Exercise the installer offline with release fixtures and a simulated macOS host."""

import hashlib
import io
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile
import unittest


INSTALLER = Path(__file__).resolve().parents[1] / "install.sh"
ARCHIVE = "noide-macos-universal.tar.gz"


def sign_manifest(release, private_key):
    manifest = release / f"{ARCHIVE}.sha256"
    subprocess.run(["openssl", "dgst", "-sha256", "-sign", str(private_key),
                    "-out", str(manifest) + ".sigstore.json", str(manifest)], check=True)


def write_release(release, version="first", symlink=False):
    payload = f"#!/bin/sh\nprintf 'noide {version}\\n'\n".encode()
    with tarfile.open(release / ARCHIVE, "w:gz") as archive:
        entry = tarfile.TarInfo("noide")
        entry.mode = 0o755
        if symlink:
            entry.type = tarfile.SYMTYPE
            entry.linkname = "/bin/sh"
            archive.addfile(entry)
        else:
            entry.size = len(payload)
            archive.addfile(entry, io.BytesIO(payload))
    digest = hashlib.sha256((release / ARCHIVE).read_bytes()).hexdigest()
    (release / f"{ARCHIVE}.sha256").write_text(f"{digest}  {ARCHIVE}\n")


class InstallerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        fixture = tempfile.TemporaryDirectory()
        cls.addClassCleanup(fixture.cleanup)
        root = Path(fixture.name)
        cls.private = root / "private.pem"
        cls.public = root / "public.pem"
        subprocess.run(["openssl", "ecparam", "-name", "prime256v1", "-genkey",
                        "-noout", "-out", str(cls.private)], check=True)
        subprocess.run(["openssl", "pkey", "-in", str(cls.private), "-pubout",
                        "-out", str(cls.public)], check=True)
        cls.fixture_release = root / "release"
        cls.fixture_release.mkdir()
        cls.installer = root / "install.sh"
        cls.make_test_runtime()
        write_release(cls.fixture_release)
        sign_manifest(cls.fixture_release, cls.private)

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="noide installer ")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.home = self.root / "home"
        self.tools = self.root / "tools"
        self.release = self.root / "release"
        self.downloads = self.root / "downloads"
        for directory in (self.home, self.tools, self.downloads):
            directory.mkdir()
        shutil.copytree(self.fixture_release, self.release)
        self.env = dict(os.environ)
        self.env.pop("NOIDE_INSTALL_DIR", None)
        self.env.pop("ZDOTDIR", None)
        self.env.update(
            HOME=str(self.home),
            PATH=f"{self.tools}:{os.environ['PATH']}",
            TMPDIR=str(self.downloads),
            TEST_RELEASE=str(self.release),
            TEST_PUBLIC_KEY=str(self.public),
            TEST_OS="Darwin",
            TEST_ARCH="arm64",
            SHELL="/bin/zsh",
        )
        self.tool("uname", '#!/bin/sh\ncase "$1" in -s) echo "$TEST_OS";; -m) echo "$TEST_ARCH";; esac\n')
        self.tool("curl", """#!/bin/sh
[ -z "$TEST_DOWNLOAD_FAIL" ] || exit 22
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output) shift; output=$1 ;;
        https://*) url=$1 ;;
    esac
    shift
done
cp "$TEST_RELEASE/${url##*/}" "$output"
""")

    def tool(self, name, contents):
        path = self.tools / name
        path.write_text(contents)
        path.chmod(0o755)

    @classmethod
    def make_test_runtime(cls):
        # Only this temporary installer trusts the offline fixture interpreter.
        # Require the same identity and issuer as the real Sigstore invocation.
        script = b"""#!/bin/sh
set -eu
[ "$1" = -I ] && [ "$2" = -m ] || exit 1
shift 2
if [ "$1" = pip ]; then
    case " $* " in *' --require-hashes '*) ;; *) exit 1 ;; esac
    exit 0
fi
[ "$1 $2 $3" = 'sigstore verify identity' ] || exit 1
shift 3
[ "$1" = --cert-identity ] && [ "$2" = 'https://github.com/strikebu77/noide/.github/workflows/macos.yml@refs/heads/main' ] || exit 1
[ "$3" = --cert-oidc-issuer ] && [ "$4" = 'https://token.actions.githubusercontent.com' ] || exit 1
[ "$5" = --bundle ] || exit 1
exec openssl dgst -sha256 -verify "$TEST_PUBLIC_KEY" -signature "$6" "$7"
"""
        data = io.BytesIO()
        with tarfile.open(fileobj=data, mode="w:gz") as tar:
            entry = tarfile.TarInfo("python/bin/python3")
            entry.mode, entry.size = 0o755, len(script)
            tar.addfile(entry, io.BytesIO(script))
        payload = data.getvalue()
        for arch in ("aarch64", "x86_64"):
            (cls.fixture_release / f"cpython-3.13.18%2B20261124-{arch}-apple-darwin-install_only_stripped.tar.gz").write_bytes(payload)
        digest = hashlib.sha256(payload).hexdigest()
        source, count = re.subn(r"python_digest=[a-f0-9]{64}", "python_digest=" + digest, INSTALLER.read_text())
        if count != 2:
            raise ValueError(f"expected two pinned runtime digests, found {count}")
        cls.installer.write_text(source)

    def run_installer(self, *args):
        result = subprocess.run(
            ["sh", str(self.installer), *args], env=self.env, text=True, capture_output=True
        )
        self.assertEqual(list(self.downloads.iterdir()), [], result.stderr)
        return result

    def test_install_and_update_for_both_architectures(self):
        for arch in ("arm64", "x86_64"):
            with self.subTest(arch=arch):
                self.env["TEST_ARCH"] = arch
                write_release(self.release, version=arch)
                sign_manifest(self.release, self.private)
                result = self.run_installer()
                self.assertEqual(result.returncode, 0, result.stderr)
                binary = self.home / ".local/bin/noide"
                self.assertEqual(subprocess.check_output([str(binary)], text=True), f"noide {arch}\n")
                self.assertEqual(binary.stat().st_mode & 0o777, 0o755)
                shortcut = binary.with_name("ni")
                self.assertTrue(shortcut.is_symlink())
                self.assertEqual(os.readlink(shortcut), "noide")
                self.assertEqual(subprocess.check_output([str(shortcut)], text=True), f"noide {arch}\n")
        self.assertEqual((self.home / ".zshrc").read_text().count("# noide command directory"), 1)

    def run_from_profile(self, profile):
        return subprocess.run(
            ["sh", "-c", '. "$1"; ni', "sh", str(profile)],
            env=self.env, text=True, capture_output=True,
        )

    def test_zsh_path_preserves_config_and_makes_command_available(self):
        profile = self.home / ".zshrc"
        original = "# existing configuration without a trailing newline"
        profile.write_text(original)
        self.assertEqual(self.run_installer().returncode, 0)
        first = profile.read_text()
        self.assertTrue(first.startswith(original + "\n"))
        self.assertEqual(self.run_installer().returncode, 0)
        self.assertEqual(profile.read_text(), first)
        result = self.run_from_profile(profile)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "noide first\n")

    def test_custom_zdotdir(self):
        dotdir = self.root / "zsh config"
        self.env["ZDOTDIR"] = str(dotdir)
        self.assertEqual(self.run_installer().returncode, 0)
        self.assertFalse((self.home / ".zshrc").exists())
        result = self.run_from_profile(dotdir / ".zshrc")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "noide first\n")

    def test_bash_configures_interactive_and_active_login_profile(self):
        self.env["SHELL"] = "/bin/bash"
        for name in [".bash_profile", ".bash_login", ".profile"]:
            with self.subTest(profile=name):
                for candidate in [".bash_profile", ".bash_login", ".profile", ".bashrc"]:
                    (self.home / candidate).unlink(missing_ok=True)
                profile = self.home / name
                profile.write_text("# existing login configuration\n")
                self.assertEqual(self.run_installer().returncode, 0)
                for config in [profile, self.home / ".bashrc"]:
                    result = self.run_from_profile(config)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(result.stdout, "noide first\n")
                if name != ".bash_profile":
                    self.assertFalse((self.home / ".bash_profile").exists())

    def test_bash_creates_login_profile_on_first_install(self):
        self.env["SHELL"] = "/bin/bash"
        self.assertEqual(self.run_installer().returncode, 0)
        result = self.run_from_profile(self.home / ".bash_profile")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "noide first\n")

    def test_path_quotes_shell_metacharacters(self):
        destination = self.root / "custom ' $bin `false` [*] directory"
        self.env["NOIDE_INSTALL_DIR"] = str(destination)
        self.assertEqual(self.run_installer().returncode, 0)
        result = self.run_from_profile(self.home / ".zshrc")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "noide first\n")

    def test_unrelated_ni_is_preserved(self):
        destination = self.home / ".local/bin"
        destination.mkdir(parents=True)
        shortcut = destination / "ni"
        shortcut.write_text("existing command\n")
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not the noide shortcut", result.stderr)
        self.assertEqual(shortcut.read_text(), "existing command\n")
        self.assertFalse((destination / "noide").exists())
        self.assertFalse((self.home / ".zshrc").exists())

    def test_custom_directory_with_spaces(self):
        destination = self.root / "custom bin"
        self.env["NOIDE_INSTALL_DIR"] = str(destination)
        self.env["PATH"] = f"{destination}:{self.env['PATH']}"
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((destination / "noide").is_file())
        self.assertIn("Run: ni (or noide)", result.stdout)
        self.assertFalse((self.home / ".zshrc").exists())

    def test_bad_checksum_preserves_existing_install(self):
        self.assertEqual(self.run_installer().returncode, 0)
        binary = self.home / ".local/bin/noide"
        previous = binary.read_bytes()
        (self.release / ARCHIVE).write_bytes(b"corrupted download")
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum verification failed", result.stderr)
        self.assertEqual(binary.read_bytes(), previous)

    def test_rejects_checksum_manifest_with_multiple_records(self):
        manifest = self.release / f"{ARCHIVE}.sha256"
        record = manifest.read_text()
        manifest.write_text(record * 2)
        sign_manifest(self.release, self.private)
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum verification failed", result.stderr)
        self.assertFalse((self.home / ".local/bin/noide").exists())

    def test_changed_archive_and_matching_checksum_require_a_new_signature(self):
        self.assertEqual(self.run_installer().returncode, 0)
        binary = self.home / ".local/bin/noide"
        previous = binary.read_bytes()
        write_release(self.release, version="replacement")
        self.env["REAL_TAR"] = shutil.which("tar")
        self.env["EXTRACTED"] = str(self.root / "payload-extracted")
        self.tool("tar", """#!/bin/sh
case "$2" in */noide-macos-universal.tar.gz) touch "$EXTRACTED";; esac
exec "$REAL_TAR" "$@"
""")
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("signature verification failed", result.stderr)
        self.assertFalse(Path(self.env["EXTRACTED"]).exists())
        self.assertEqual(binary.read_bytes(), previous)

    def test_missing_signature_stops_installation(self):
        (self.release / f"{ARCHIVE}.sha256.sigstore.json").unlink()
        self.assertNotEqual(self.run_installer().returncode, 0)
        self.assertFalse((self.home / ".local/bin/noide").exists())

    def test_rejects_a_changed_verifier_runtime(self):
        for runtime in self.release.glob("cpython-*.tar.gz"):
            runtime.write_bytes(b"changed")
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("verifier runtime checksum", result.stderr)
        self.assertFalse((self.home / ".local/bin/noide").exists())

    def test_failed_replacement_preserves_existing_install_and_cleans_staging(self):
        self.assertEqual(self.run_installer().returncode, 0)
        binary = self.home / ".local/bin/noide"
        previous = binary.read_bytes()
        write_release(self.release, version="replacement")
        sign_manifest(self.release, self.private)
        self.tool("mv", "#!/bin/sh\nexit 1\n")
        self.assertNotEqual(self.run_installer().returncode, 0)
        self.assertEqual(binary.read_bytes(), previous)
        self.assertEqual(list(binary.parent.glob(".noide.*")), [])

    def test_download_failure_does_not_install(self):
        self.env["TEST_DOWNLOAD_FAIL"] = "1"
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("download failed", result.stderr)
        self.assertFalse((self.home / ".local/bin/noide").exists())
        self.assertFalse((self.home / ".zshrc").exists())

    def test_rejects_symlink_payload(self):
        write_release(self.release, symlink=True)
        sign_manifest(self.release, self.private)
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("regular noide binary", result.stderr)
        self.assertFalse((self.home / ".local/bin/noide").exists())

    def test_unsupported_platform_and_relative_directory(self):
        self.env["TEST_OS"] = "Linux"
        self.assertNotEqual(self.run_installer().returncode, 0)
        self.env["TEST_OS"] = "Darwin"
        self.env["TEST_ARCH"] = "riscv64"
        self.assertNotEqual(self.run_installer().returncode, 0)
        self.env["TEST_ARCH"] = "arm64"
        self.env["NOIDE_INSTALL_DIR"] = "relative/bin"
        self.assertNotEqual(self.run_installer().returncode, 0)
        self.assertFalse((self.home / ".local").exists())

    def test_help_works_on_any_platform(self):
        self.env["TEST_OS"] = "Linux"
        result = self.run_installer("--help")
        self.assertEqual(result.returncode, 0)
        self.assertIn("NOIDE_INSTALL_DIR", result.stdout)


@unittest.skipUnless(os.environ.get("NOIDE_SIGNED_DIST"), "requires a signed nightly from CI")
class SignedNightlyTest(unittest.TestCase):
    def test_install_signed_workflow_artifact(self):
        # Point only nightly downloads at this run's artifact. Use the real
        # bootstrap, trust roots, signature verifier, archive and executable.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            curl = root / "curl"
            curl.write_text("""#!/bin/sh
for arg do url=$arg; done
case "$url" in
    https://github.com/strikebu77/noide/releases/download/nightly/*)
        while [ "$1" != --output ]; do shift; done
        cp "$NOIDE_SIGNED_DIST/${url##*/}" "$2" ;;
    *) exec "$REAL_CURL" "$@" ;;
esac
""")
            curl.chmod(0o755)
            dest = root / "bin"
            env = dict(os.environ, HOME=directory, TMPDIR=directory, NOIDE_INSTALL_DIR=str(dest),
                       ZDOTDIR=directory, SHELL="/bin/zsh", REAL_CURL=shutil.which("curl"),
                       PATH=f"{root}:{os.environ['PATH']}")
            subprocess.run(["sh", str(INSTALLER)], env=env, check=True)
            result = subprocess.check_output([str(dest / "ni"), "--version"], text=True)
            self.assertTrue(result.startswith("noide "), result)


if __name__ == "__main__":
    unittest.main()
