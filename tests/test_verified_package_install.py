"""Exercise the package update entry point with harmless stand-ins for sudo/pacman."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


INSTALLER = Path(__file__).resolve().parents[1] / "scripts/install.sh"


class PackageInstallTest(unittest.TestCase):
    def run_case(self, *, digest=True, identity="omarchy-quickshare 0.3.10-1",
                 release="1", pacman_status=0, artifact="regular", tamper="none"):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            scripts = root / "scripts"
            scripts.mkdir()
            (root / "state").mkdir()
            (root / "cache").mkdir()
            (root / "packaging").mkdir()
            (root / "manifest.json").write_text('{"version": "0.3.10"}')
            (root / "packaging/PKGBUILD").write_text(f"pkgrel={release}\n")
            bindir = root / "bin"
            bindir.mkdir()

            def script(path, body):
                path.write_text("#!/bin/bash\nset -eu\n" + body)
                path.chmod(0o700)

            (scripts / "install.sh").write_text(
                INSTALLER.read_text().replace("/usr/bin/sudo", str(bindir / "sudo"))
            )
            (scripts / "service-common.sh").write_text("""
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
STATE_DIR="$ROOT/state"
SYSTEM_BINARY="$ROOT/bin/backend"
BINARY="$ROOT/no-user-backend"
NAUTILUS_REGISTERED=false
BACKEND_DATA="$ROOT/no-backend-data"
initialize() { :; }
check_checkout() { :; }
check_resources() { :; }
check_idle() { :; }
pause_service() { echo pause >> "$TRACE"; }
install_unit() { echo "service:$1" >> "$TRACE"; }
package_installed() { :; }
require_commands() { :; }
confirm() { :; }
backend_supported() { :; }
owned_file() { return 1; }
say() { :; }
fail() { printf '%s\n' "$1" >&2; exit 1; }
""")
            script(scripts / "build-package.sh", """
mkdir -p "$QUICKSHARE_PACKAGE_OUTPUT"
p="$QUICKSHARE_PACKAGE_OUTPUT/omarchy-quickshare-0.3.10-1-x86_64.pkg.tar.zst"
printf 'synthetic fixture\n' > "$p"
case $ARTIFACT in
  multiple) cp "$p" "$p.sig";;
  symlink) mv "$p" "$QUICKSHARE_PACKAGE_OUTPUT/original"; ln -s "$QUICKSHARE_PACKAGE_OUTPUT/original" "$p";;
  missing) rm "$p";;
  fifo) rm "$p"; mkfifo "$p";;
  directory) rm "$p"; mkdir "$p";;
esac
""")
            script(bindir / "backend", 'printf "omarchy-quickshare 0.3.10\\n"\n')
            script(bindir / "sudo", r"""
[[ $1 == -- && $2 == /usr/bin/bash && $3 == -p && $4 == -c ]]
program=$5
shift 5
export SOURCE_PACKAGE=$2
if [[ $TAMPER == before-copy ]]; then
  printf "changed after hashing\n" > "$SOURCE_PACKAGE"
  echo mutate-before-copy >> "$TRACE"
fi
# Run the exact verification body with test substitutes, never real sudo.
program=${program//'$EUID == 0 && '/}
program=${program//\/var\/cache\//"$CASE_ROOT/cache/"}
program=${program//\/usr\/bin\/pacman/"$CASE_ROOT/bin/pacman"}
program=${program//\/usr\/bin\/setpriv/"$CASE_ROOT/bin/setpriv"}
SUDO_UID=123 SUDO_GID=123 /usr/bin/bash -p -c "$program" "$@"
""")
            script(bindir / "setpriv", """
[[ $1 == --reuid && $2 == 123 && $3 == --regid && $4 == 123 ]]
[[ $5 == --clear-groups && $6 == --no-new-privs && $7 == -- && $8 == /usr/bin/dd ]]
# The unprivileged reader must never inherit a writable regular-file target.
# Directory permissions cannot revoke a file descriptor already handed over.
test ! -f /proc/self/fd/1
shift 7
"$@"
""")
            script(bindir / "pacman", """
[[ $2 == -- && $3 == "$CASE_ROOT/cache/"*/package.pkg.tar ]]
test "$(stat -c %a "$(dirname "$3")")" == 700
test "$(stat -c %a "$3")" == 600
test "$(cat "$3")" == 'synthetic fixture'
case $1 in
  -Qp) if [[ $TAMPER == after-copy ]]; then
         printf "changed during verification\n" > "$SOURCE_PACKAGE"
         echo mutate-original >> "$TRACE"
       fi
       printf '%s\n' "$3" > "$CASE_ROOT/queried"
       echo query >> "$TRACE"; printf '%s\n' "$PACKAGE_IDENTITY";;
  -U) test "$(cat "$CASE_ROOT/queried")" == "$3"
      echo install >> "$TRACE"; exit "$PACMAN_STATUS";;
  *) exit 4;;
esac
""")
            if not digest:
                script(bindir / "sha256sum", "printf '%064d  -\\n' 0\n")
            env = dict(os.environ, PATH=f"{bindir}:{os.environ['PATH']}",
                       CASE_ROOT=work, TRACE=str(root / "trace"),
                       ARTIFACT=artifact, TAMPER=tamper, PACKAGE_IDENTITY=identity,
                       PACMAN_STATUS=str(pacman_status))
            for key in ("BASH_ENV", "ENV"):
                env.pop(key, None)
            result = subprocess.run(
                ["/usr/bin/bash", str(scripts / "install.sh"), "update"],
                env=env, capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(list((root / "cache").iterdir()), [])
            trace = root / "trace"
            return result, trace.read_text().splitlines() if trace.exists() else []

    def test_verified_copy_is_used_for_query_and_install(self):
        result, trace = self.run_case()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(trace, ["pause", "query", "install", "service:package"])

    def test_replacement_after_hash_is_rejected_before_package_query(self):
        result, trace = self.run_case(tamper="before-copy")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(trace, ["pause", "mutate-before-copy"])

    def test_changing_original_after_copy_does_not_change_installation(self):
        result, trace = self.run_case(tamper="after-copy")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(trace, ["pause", "mutate-original", "query", "install", "service:package"])

    def test_wrong_digest_never_reaches_package_manager(self):
        result, trace = self.run_case(digest=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(trace, ["pause"])

    def test_wrong_name_version_or_revision_never_installs(self):
        for identity in ("other 0.3.10-1", "omarchy-quickshare 0.3.9-1",
                         "omarchy-quickshare 0.3.10-2"):
            with self.subTest(identity=identity):
                result, trace = self.run_case(identity=identity)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(trace, ["pause", "query"])

    def test_expected_revision_comes_from_recipe(self):
        result, trace = self.run_case(release="2.1", identity="omarchy-quickshare 0.3.10-2.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(trace[-1:], ["service:package"])

    def test_bad_artifact_selection_does_not_pause_service(self):
        for artifact in ("missing", "multiple", "symlink", "fifo", "directory"):
            with self.subTest(artifact=artifact):
                result, trace = self.run_case(artifact=artifact)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(trace, [])

    def test_failed_install_does_not_start_service(self):
        result, trace = self.run_case(pacman_status=1)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(trace, ["pause", "query", "install"])


if __name__ == "__main__":
    unittest.main()
