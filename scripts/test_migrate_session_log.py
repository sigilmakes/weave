"""Synthetic session logs only; the converter never touches a live root here."""

import contextlib
import io
import os
import stat
import tempfile
import unittest
from pathlib import Path

import migrate_session_log as migrate

TS = "2026-10-30T04:00:00.000Z"


def envelope(seq, body, ts=TS):
    return b'{"seq":%d,"ts":"%s","crc":"%08x","row":%s}' % (
        seq,
        ts.encode("utf-8"),
        migrate.checksum(seq, body),
        body,
    )


def with_crc(seq, body, checksum):
    return b'{"seq":%d,"ts":"%s","crc":"%s","row":%s}' % (
        seq,
        TS.encode("utf-8"),
        checksum,
        body,
    )


BODY_WITH_ESCAPES = (
    b'{"type":"message","text":"he said \\"hi\\" and \\\\ bye",'
    b'"emoji":"\xf0\x9f\x99\x82","path":"C:\\\\tmp","tab":"a\\tb"}'
)


class SessionLogCase(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.root = self.directory / "sessions"
        self.root.mkdir()
        self.backup_root = self.directory / "sessions.pre-bare"

    def write(self, name, content):
        path = self.root / name
        path.write_bytes(content)
        return path

    def run_script(self, *arguments):
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = migrate.main(["--root", str(self.root), *arguments])
        return code, stdout.getvalue(), stderr.getvalue()

    def convert(self, path):
        code, stdout, stderr = self.run_script("--apply")
        self.assertEqual(code, 0, stderr)
        return path.read_bytes()

    def assert_refused(self, content, name="refused.jsonl"):
        path = self.write(name, content)
        code, stdout, stderr = self.run_script()
        self.assertEqual(code, 1)
        self.assertIn("refused", stderr)
        self.assertEqual(path.read_bytes(), content)
        code, stdout, stderr = self.run_script("--apply")
        self.assertEqual(code, 1)
        self.assertEqual(path.read_bytes(), content)
        self.assertFalse(self.backup_root.exists())
        return stderr


class RowBytesTests(SessionLogCase):
    def test_escaped_quotes_and_unicode_survive_byte_for_byte(self):
        path = self.write("a.jsonl", envelope(1, BODY_WITH_ESCAPES) + b"\n")
        self.assertEqual(self.convert(path), BODY_WITH_ESCAPES + b"\n")

    def test_key_order_is_the_row_s_own(self):
        body = b'{"z":1,"a":{"y":2,"b":[3,{"q":"\\u00e9"}]},"type":"x"}'
        path = self.write("a.jsonl", envelope(1, body) + b"\n")
        self.assertEqual(self.convert(path), body + b"\n")

    def test_envelope_member_order_does_not_matter(self):
        body = b'{"type":"message"}'
        line = b'{"row":%s,"crc":"%08x","ts":"%s","seq":1}' % (
            body,
            migrate.checksum(1, body),
            TS.encode("utf-8"),
        )
        path = self.write("a.jsonl", line + b"\n")
        self.assertEqual(self.convert(path), body + b"\n")


class EnvelopeShapeTests(SessionLogCase):
    def test_missing_member_is_refused(self):
        self.assert_refused(b'{"seq":1,"ts":"%s","row":{"type":"x"}}\n' % TS.encode())

    def test_extra_member_is_refused(self):
        body = b'{"type":"x"}'
        self.assert_refused(
            b'{"seq":1,"ts":"%s","crc":"%08x","row":%s,"extra":1}\n'
            % (TS.encode(), migrate.checksum(1, body), body)
        )

    def test_duplicate_member_is_refused(self):
        body = b'{"type":"x"}'
        checksum = b"%08x" % migrate.checksum(1, body)
        self.assert_refused(
            b'{"seq":1,"seq":1,"ts":"%s","crc":"%s","row":%s}\n' % (TS.encode(), checksum, body)
        )

    def test_a_null_member_is_still_an_envelope(self):
        self.assert_refused(b'{"seq":null,"type":"message"}\n')

    def test_seq_must_be_the_line_s_position(self):
        body = b'{"type":"x"}'
        self.assert_refused(envelope(1, body) + b"\n" + envelope(3, body) + b"\n")

    def test_checksum_must_match_the_row(self):
        body = b'{"type":"x"}'
        broken = b'{"seq":1,"ts":"%s","crc":"%08x","row":%s}\n' % (
            TS.encode(),
            migrate.checksum(1, body) ^ 1,
            body,
        )
        self.assert_refused(bare_line() + broken)

    def test_checksum_field_must_be_eight_hex_digits(self):
        body = b'{"type":"x"}'
        for checksum in (b"4fcc007", b"0" * 9, b"zzzzzzzz"):
            with self.subTest(checksum=checksum):
                self.assert_refused(with_crc(1, body, checksum) + b"\n")

    def test_a_truncated_envelope_is_refused_not_left_as_a_row(self):
        body = b'{"type":"x"}'
        complete = envelope(1, body)
        self.assert_refused(complete + b"\n" + complete[: len(complete) // 2])

    def test_a_bad_line_refuses_the_envelopes_before_it(self):
        body = b'{"type":"x"}'
        content = envelope(1, body) + b"\n" + envelope(2, body).replace(b'"row"', b'"raw"') + b"\n"
        path = self.write("a.jsonl", content)
        code, stdout, stderr = self.run_script("--apply")
        self.assertEqual(code, 1)
        self.assertIn("refused", stderr)
        self.assertEqual(path.read_bytes(), content)


class FileShapeTests(SessionLogCase):
    def test_mixed_file_converts_only_the_envelopes(self):
        first, third = b'{"type":"one","n":1}', b'{"type":"three","n":3}'
        bare = b'{"type":"two","n":2}'
        content = envelope(1, first) + b"\n" + bare + b"\n" + envelope(3, third) + b"\n"
        path = self.write("mixed.jsonl", content)
        self.assertEqual(self.convert(path), first + b"\n" + bare + b"\n" + third + b"\n")

    def test_a_bare_file_is_untouched(self):
        content = b'{"type":"a"}\n{"type":"b"}\n'
        path = self.write("bare.jsonl", content)
        before = path.stat()
        code, stdout, stderr = self.run_script()
        self.assertEqual(code, 0)
        self.assertIn("bare 1", stdout)
        code, stdout, stderr = self.run_script("--apply")
        self.assertEqual(code, 0)
        after = path.stat()
        self.assertEqual(path.read_bytes(), content)
        self.assertEqual(after.st_mtime_ns, before.st_mtime_ns)
        self.assertEqual(after.st_ino, before.st_ino)
        self.assertFalse(self.backup_root.exists())
        self.assertEqual(sorted(os.listdir(self.root)), [".migrate.lock", "bare.jsonl"])

    def test_a_directory_of_bare_files_is_a_no_op(self):
        logs = {f"{name}.jsonl": b'{"type":"%s"}\n' % name.encode() for name in ("a", "b")}
        paths = {name: self.write(name, content) for name, content in logs.items()}
        inodes = {name: path.stat().st_ino for name, path in paths.items()}
        code, stdout, stderr = self.run_script("--apply")
        self.assertEqual(code, 0, stderr)
        self.assertIn("total 2, converted 0, bare 2, refused 0", stdout)
        for name, path in paths.items():
            self.assertEqual(path.read_bytes(), logs[name])
            self.assertEqual(path.stat().st_ino, inodes[name])
        self.assertEqual(sorted(os.listdir(self.root)), [".migrate.lock", "a.jsonl", "b.jsonl"])

    def test_a_missing_final_newline_stays_missing(self):
        first, last = b'{"type":"one"}', b'{"type":"last"}'
        path = self.write("tail.jsonl", envelope(1, first) + b"\n" + envelope(2, last))
        self.assertEqual(self.convert(path), first + b"\n" + last)


class ApplyTests(SessionLogCase):
    def test_apply_writes_a_verified_backup_before_replacing(self):
        body = b'{"type":"message","text":"keep me"}'
        original = envelope(1, body) + b"\n"
        path = self.write("a.jsonl", original)
        code, stdout, stderr = self.run_script("--apply")
        self.assertEqual(code, 0, stderr)
        self.assertIn("applied: total 1, converted 1, bare 0, refused 0", stdout)
        self.assertIn("backups:", stdout)
        self.assertEqual((self.backup_root / "a.jsonl").read_bytes(), original)
        self.assertEqual(path.read_bytes(), body + b"\n")

    def test_apply_honours_an_explicit_backup_root(self):
        body = b'{"type":"message"}'
        path = self.write("a.jsonl", envelope(1, body) + b"\n")
        elsewhere = self.directory / "elsewhere"
        code, stdout, stderr = self.run_script("--apply", "--backup-root", str(elsewhere))
        self.assertEqual(code, 0, stderr)
        self.assertEqual((elsewhere / "a.jsonl").read_bytes(), envelope(1, body) + b"\n")
        self.assertEqual(path.read_bytes(), body + b"\n")

    def test_apply_preserves_mode_and_mtime(self):
        body = b'{"type":"message"}'
        path = self.write("a.jsonl", envelope(1, body) + b"\n")
        os.chmod(path, 0o640)
        stamp = 1_700_000_000_123_456_789
        os.utime(path, ns=(stamp, stamp))
        self.convert(path)
        after = path.stat()
        self.assertEqual(stat.S_IMODE(after.st_mode), 0o640)
        self.assertEqual(after.st_mtime_ns, stamp)

    def test_apply_leaves_no_temporary_file_behind(self):
        body = b'{"type":"message"}'
        path = self.write("a.jsonl", envelope(1, body) + b"\n")
        self.convert(path)
        self.assertEqual(sorted(os.listdir(self.root)), [".migrate.lock", "a.jsonl"])
        self.assertEqual(sorted(os.listdir(self.backup_root)), ["a.jsonl"])

    def test_the_dry_run_changes_nothing(self):
        body = b'{"type":"message"}'
        content = envelope(1, body) + b"\n"
        path = self.write("a.jsonl", content)
        code, stdout, stderr = self.run_script()
        self.assertEqual(code, 0, stderr)
        self.assertIn("would convert a.jsonl (1 envelopes)", stdout)
        self.assertIn("dry run: total 1, to convert 1, bare 0, refused 0", stdout)
        self.assertEqual(path.read_bytes(), content)
        self.assertFalse(self.backup_root.exists())


def bare_line():
    return b'{"type":"bare","n":2}\n'


if __name__ == "__main__":
    unittest.main()
