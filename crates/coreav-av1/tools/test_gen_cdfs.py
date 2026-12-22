"""Checks that gen_cdfs.py refuses specification text it cannot read exactly.

    python3 -I -m unittest discover -s crates/coreav-av1/tools -p 'test_gen_cdfs.py'
"""
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gen_cdfs  # noqa: E402

NAMES = {"CONTEXTS": 2, "MODES": 3, "COEFF_CDF_Q_CTXS": 4}


def page(*paragraphs, code=(), rows=()):
    html = "".join(f"<p>{p}</p>" for p in paragraphs)
    html += "".join(f"<pre>{c}</pre>" for c in code)
    html += "<table>" + "".join("<tr>" + "".join(f"<td>{c}</td>" for c in r) + "</tr>" for r in rows) + "</table>"
    spec = gen_cdfs.Spec()
    spec.feed(html)
    spec.close()
    return spec


class Refusals(unittest.TestCase):
    def refuses(self, f, *args):
        with self.assertRaises(SystemExit):
            f(*args)

    def test_a_table_reads_as_declared(self):
        tables = gen_cdfs.default_tables(
            ["Default_A_Cdf[ CONTEXTS ][ MODES + 1 - 1 ] = {\n { 128*128, 32768, 0, },\n { 1, 32768, 0 }\n}"], NAMES
        )
        self.assertEqual(tables, {"Default_A_Cdf": ([2, 3], [[16384, 32768, 0], [1, 32768, 0]])})

    def test_shapes_must_match_the_dimensions(self):
        self.refuses(gen_cdfs.default_tables, ["Default_A_Cdf[ CONTEXTS ][ 3 ] = { { 1, 32768, 0 } }"], NAMES)
        self.refuses(gen_cdfs.default_tables, ["Default_A_Cdf[ CONTEXTS ][ 3 ] = { { 1, 32768, 0 }, { 1, 32768 } }"], NAMES)
        self.refuses(gen_cdfs.default_tables, ["Default_A_Cdf[ 3 ] = { { 1, 32768, 0 } }"], NAMES)

    def test_each_innermost_array_is_a_cdf(self):
        for body in ("{ 2, 1, 32768, 0 }", "{ 1, 2, 32767, 0 }", "{ 1, 2, 32768, 1 }", "{ -1, 2, 32768, 0 }"):
            self.refuses(gen_cdfs.default_tables, [f"Default_A_Cdf[ 4 ] = {body}"], NAMES)

    def test_unknown_names_and_text_are_refused(self):
        self.refuses(gen_cdfs.default_tables, ["Default_A_Cdf[ UNKNOWN ] = { 1, 32768, 0 }"], NAMES)
        self.refuses(gen_cdfs.default_tables, ["Default_A_Cdf[ 3 ] = { 1, X, 0 }"], NAMES)
        self.refuses(gen_cdfs.default_tables, ["Default_A_Cdf[ 3 ] = { 1, 32768, 0"], NAMES)

    def test_a_table_declared_twice_is_refused(self):
        self.refuses(gen_cdfs.default_tables, ["Default_A_Cdf[ 3 ] = { 1, 32768, 0 }"] * 2, NAMES)

    def test_constants_with_two_values_are_left_out(self):
        rows = [["A_B", "1", "a"], ["A_B", "2", "b"], ["C", "3", "c"]] + [[f"N{i}", str(i), ""] for i in range(100)]
        names = gen_cdfs.constants(page(rows=rows).tables)
        self.assertNotIn("A_B", names)
        self.assertEqual(names["C"], 3)

    def test_frame_arrays_follow_the_semantics(self):
        tables = {
            "Default_A_Cdf": ([2, 3], None),
            "Default_B_Cdf": ([3], None),
            "Default_C_Cdf": ([4, 3], None),
        }
        spec = page(
            "init_non_coeff_cdfs is a function call that indicates that the CDF tables which are not used",
            "ACdf is set to a copy of Default_A_Cdf",
            "BCdf[ i ][ comp ] is set to a copy of Default_B_Cdf for i = 0..CONTEXTS-1 and comp = 0..1",
            "init_coeff_cdfs( ) is a function call that indicates",
            "The variable idx is derived as follows:",
            "If base_q_idx is less than or equal to 20, idx is set equal to 0.",
            "Otherwise, if base_q_idx is less than or equal to 60, idx is set equal to 1.",
            "Otherwise, if base_q_idx is less than or equal to 120, idx is set equal to 2.",
            "Otherwise, idx is set equal to 3.",
            "CCdf is set to a copy of Default_C_Cdf[ idx ].",
            "load_cdfs( ctx ) is a function call that indicates",
        )
        arrays, thresholds = gen_cdfs.frame_arrays(spec.paragraphs, NAMES, tables)
        self.assertEqual(thresholds, [20, 60, 120])
        self.assertEqual(
            arrays,
            [
                ("ACdf", "Default_A_Cdf", [], [2, 3], False),
                ("BCdf", "Default_B_Cdf", [2, 2], [3], False),
                ("CCdf", "Default_C_Cdf", [], [3], True),
            ],
        )
        broken = [p.replace("Default_A_Cdf", "Default_D_Cdf") for p in spec.paragraphs]
        self.refuses(gen_cdfs.frame_arrays, broken, NAMES, tables)
        reworded = [p.replace("is set to a copy of Default_A", "is a copy of Default_A") for p in spec.paragraphs]
        self.refuses(gen_cdfs.frame_arrays, reworded, NAMES, tables)
        no_idx = [p.replace("Default_C_Cdf[ idx ]", "Default_C_Cdf") for p in spec.paragraphs]
        self.refuses(gen_cdfs.frame_arrays, no_idx, NAMES, tables)
        missing_threshold = [p for p in spec.paragraphs if "60" not in p]
        self.refuses(gen_cdfs.frame_arrays, missing_threshold, NAMES, tables)

    def test_field_names(self):
        self.assertEqual(gen_cdfs.snake("UVModeCflNotAllowedCdf"), "uv_mode_cfl_not_allowed")
        self.assertEqual(gen_cdfs.snake("Tx8x8Cdf"), "tx_8x8")
        self.assertEqual(gen_cdfs.snake("PartitionW128Cdf"), "partition_w128")
        self.assertEqual(gen_cdfs.snake("DeltaLFMultiCdf"), "delta_lf_multi")
        self.assertEqual(gen_cdfs.snake("MvClass0HpCdf"), "mv_class0_hp")


if __name__ == "__main__":
    unittest.main()
