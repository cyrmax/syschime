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

    def test_retains_udev_readme_attribution(self):
        attribution = (
            "## License\nCopyright © 2017 Victoria Brekenfeld\n"
            "Copyright © 2015 David Cuddeback\n\n"
            "Distributed under the [MIT License](LICENSE)."
        )
        self.write("README.md", f"# udev\n\n{attribution}\n\n## Other\nNot a license notice.\n")
        _, documents = self.documents("MIT", "udev 0.9.3")
        self.assertIn(("README.md (license excerpt)", [attribution]), documents)
        self.write("README.md", attribution.replace("Copyright © 2017 Victoria Brekenfeld\n", ""))
        with self.assertRaisesRegex(ReviewRequired, "Victoria Brekenfeld.*README.md"):
            self.documents("MIT", "udev 0.9.3")

    def test_retains_uds_windows_third_party_notices(self):
        notice = "Third Party Notices\n\n" + MIT_FIXTURE.rstrip()
        with self.assertRaisesRegex(ReviewRequired, "missing reviewed files: THIRDPARTYNOTICES"):
            self.documents("MIT", "uds_windows 1.2.1")
        self.write("THIRDPARTYNOTICES", notice + "\n")
        _, documents = self.documents("MIT", "uds_windows 1.2.1")
        self.assertIn(("THIRDPARTYNOTICES", [notice]), documents)
        with self.assertRaisesRegex(ReviewRequired, "review additional licensing document"):
            self.documents("MIT", "uds_windows 1.2.2")

    def test_retains_uuid_vendored_getrandom_license(self):
        notice = (
            "Vendored from `getrandom`: https://example.invalid/fixture\n\n"
            "Copyright (c) 2018-2024 The rust-random Project Developers\n"
            "Copyright (c) 2014 The Rust Project Developers\n\n"
            + MIT_FIXTURE.split("\n\n", 1)[1]
            + "DEALINGS IN THE SOFTWARE."
        )
        path = "src/rng.rs"
        indented = "\n".join("        " + line if line else "" for line in notice.split("\n"))
        self.write(path, f"        /*\n        Other prose.\n\n{indented}\n        */\n")
        _, documents = self.documents("MIT OR Apache-2.0", "uuid 1.29.3")
        self.assertIn((f"{path} (vendored getrandom notice)", [notice]), documents)
        self.write(path, f"/*\n{notice.replace('DEALINGS IN THE SOFTWARE.', '')}\n*/\n")
        with self.assertRaisesRegex(ReviewRequired, "DEALINGS IN THE SOFTWARE.*src/rng.rs"):
            self.documents("MIT OR Apache-2.0", "uuid 1.29.3")

    def test_rejects_unreviewed_source_spdx(self):
        self.write("src/lib.rs", "// SPDX-License-Identifier: BSD-3-Clause\n")
        with self.assertRaisesRegex(ReviewRequired, "review SPDX license 'BSD-3-Clause'"):
            source_notices("example 1.0.0", "MIT", ["src/lib.rs"], self.crate)


if __name__ == "__main__":
    unittest.main()
