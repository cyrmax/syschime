# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 Kirill Belousov

from pathlib import Path
import runpy
import tempfile
import unittest

script = runpy.run_path(str(Path(__file__).with_name("check-notices.py")))
license_documents = script["license_documents"]
source_notices = script["source_notices"]
ReviewRequired = script["ReviewRequired"]

MIT_FIXTURE = (
    "Copyright (c) Example Holder\n\n"
    "Permission is hereby granted, free of charge, in this test fixture.\n"
    "The above copyright notice belongs to the test fixture.\n"
    'THE SOFTWARE IS PROVIDED "AS IS", in this test fixture.\n'
)


class NoticeTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.crate = Path(temporary.name)
        self.write("LICENSE-MIT", MIT_FIXTURE)

    def write(self, name, text):
        path = self.crate / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def documents(self, expression, package="example 1.0.0"):
        files = sorted(
            file.relative_to(self.crate).as_posix()
            for file in self.crate.rglob("*") if file.is_file()
        )
        return license_documents(
            package, {"license": expression, "license_file": None}, files, self.crate
        )

    def test_selects_mit_and_retains_notice(self):
        self.write("LICENSE-APACHE", "an unselected alternative")
        self.write("NOTICE.txt", "Attribution from the upstream notice.  \n")
        selected, documents = self.documents("Apache-2.0 OR MIT")
        self.assertEqual(selected, "MIT")
        self.assertEqual([name for name, _ in documents], ["LICENSE-MIT", "NOTICE.txt"])
        self.assertEqual("\n\n".join(documents[0][1]), MIT_FIXTURE.rstrip())
        self.assertEqual(documents[1][1], ["Attribution from the upstream notice."])

    def test_compound_license_requires_both_texts(self):
        expression = "(MIT OR Apache-2.0) AND Unicode-3.0"
        with self.assertRaisesRegex(ReviewRequired, "missing reviewed files: LICENSE-UNICODE"):
            self.documents(expression, "unicode-ident 1.0.27")
        self.write("LICENSE-UNICODE", "UNICODE LICENSE V3\nFixture copyright and permission notice.")
        selected, documents = self.documents(expression, "unicode-ident 1.0.27")
        self.assertEqual(selected, "MIT AND Unicode-3.0")
        self.assertEqual([name for name, _ in documents], ["LICENSE-MIT", "LICENSE-UNICODE"])

    def test_rejects_unreviewed_terms(self):
        with self.assertRaisesRegex(ReviewRequired, "unhandled Cargo license expression"):
            self.documents("MIT AND MPL-2.0")
        self.write("src/embedded/LICENSE", "new bundled code terms")
        with self.assertRaisesRegex(ReviewRequired, "review additional licensing document"):
            self.documents("MIT")

    def test_rejects_unreviewed_source_spdx(self):
        self.write("src/lib.rs", "// SPDX-License-Identifier: BSD-3-Clause\n")
        with self.assertRaisesRegex(ReviewRequired, "review SPDX license 'BSD-3-Clause'"):
            source_notices("example 1.0.0", "MIT", ["src/lib.rs"], self.crate)


if __name__ == "__main__":
    unittest.main()
