"""Checks that gen_tables.py refuses specification text it cannot read exactly.

    python3 -I -m unittest discover -s crates/coreav-av1/tools -p 'test_gen_tables.py'
"""
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gen_tables  # noqa: E402

NAMES = {"SIZES": 2, "BLOCK_8X8": 3}


class Tables(unittest.TestCase):
    def refuses(self, f, *args):
        with self.assertRaises(SystemExit):
            f(*args)

    def test_a_table_reads_with_symbolic_entries(self):
        decls = gen_tables.declarations(["A_Table[ SIZES ][ 2 ] = {\n  { BLOCK_8X8, 1 << 2 }, // note\n  { 0, -1 }\n}"])
        self.assertEqual(gen_tables.table("A_Table", decls, NAMES), ([2, 2], [[3, 4], [0, -1]]))

    def test_a_table_is_declared_once(self):
        self.refuses(gen_tables.table, "A_Table", gen_tables.declarations([]), NAMES)
        decls = gen_tables.declarations(["A_Table[ 1 ] = { 1 }", "A_Table[ 1 ] = { 2 }"])
        self.refuses(gen_tables.table, "A_Table", decls, NAMES)

    def test_shapes_must_match_the_dimensions(self):
        self.refuses(gen_tables.table, "A_Table", gen_tables.declarations(["A_Table[ SIZES ] = { 1, 2, 3 }"]), NAMES)

    def test_commas_are_restored_only_where_listed(self):
        self.refuses(gen_tables.table, "A_Table", gen_tables.declarations(["A_Table[ 2 ] = {\n 1\n 2\n}"]), NAMES)
        self.assertEqual(gen_tables.restore_commas("Split_Tx_Size", "{\n A,\n B\n C\n}"), "{\n A,\n B,\n C\n}")
        self.refuses(gen_tables.restore_commas, "Split_Tx_Size", "{\n A,\n B,\n C\n}")

    def scans(self, **changed):
        tables = {}
        for name in gen_tables.SCANS:
            w, h = (int(x) for x in name.rsplit("_", 1)[1].split("x"))
            if name.startswith("Mcol"):
                order = [r * w + c for c in range(w) for r in range(h)]
            else:
                order = list(range(w * h))
            tables[name] = ([w * h], changed.get(name, order))
        return tables

    def transposes(self):
        rows = []
        for name in gen_tables.SCANS:
            if name.startswith("Mrow"):
                w, h = (int(x) for x in name.rsplit("_", 1)[1].split("x"))
                rows.append([name, f"Mcol_Scan_{h}x{w}"])
                rows.append([f"Mcol_Scan_{h}x{w}", name])
        return [r for r in rows if r[0] in gen_tables.SCANS and r[1] in gen_tables.SCANS]

    def test_scans_are_orderings_and_listed_transposes_are_transposes(self):
        gen_tables.scan_checks(self.scans(), self.transposes())
        first = gen_tables.SCANS[0]
        w, h = (int(x) for x in first.rsplit("_", 1)[1].split("x"))
        self.refuses(gen_tables.scan_checks, self.scans(**{first: [0] * (w * h)}), self.transposes())
        swapped = list(range(w * h))
        swapped[1], swapped[2] = 2, 1
        self.refuses(gen_tables.scan_checks, self.scans(Mrow_Scan_4x4=swapped), self.transposes())
        self.refuses(gen_tables.scan_checks, self.scans(), self.transposes()[:9])


if __name__ == "__main__":
    unittest.main()
