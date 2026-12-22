#!/usr/bin/env python3
"""Generate the AV1 decoder's and pixel kernels' tables from the AV1 specification.

The specification is the HTML page gen_cdfs.py reads, pinned by the same
SHA-256. Each table named in TABLES is found by its declaration in the
specification's code blocks, its dimensions resolved with the constants of
section 3 and of the tables that name values, its braces checked to nest
exactly as those dimensions say, and symbolic entries such as BLOCK_8X8 or
SIG_COEF_CONTEXTS_2D + 5 replaced by their values. Each scan table must be
an ordering of its block's positions, and the pairs the scan table section
lists as transposes must be transposes. The constants in CONSTANTS are
written with the values the specification gives them; the SINPI constants
of the inverse ADST4 process come from the two-column table beside it.

No table is typed by hand, and nothing comes from another implementation.

    python3 -I crates/coreav-av1/tools/gen_tables.py --spec av1-spec.html \\
        --out crates/coreav-av1/src/tables.rs \\
        --kernels-out crates/coreav-kernels-av1/src/tables.rs [--check]

The tables of the pixel kernels (KERNEL_TABLES) go to --kernels-out, the
rest to --out. With --check the files are compared, not written, and any
difference fails (.github/workflows/av1-conformance.yml).
"""
import argparse
import hashlib
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gen_cdfs  # noqa: E402
from gen_cdfs import fail, initializer, shape_check  # noqa: E402

GEOMETRY = [
    "Mi_Width_Log2", "Mi_Height_Log2", "Num_4x4_Blocks_Wide", "Num_4x4_Blocks_High",
    "Max_Tx_Size_Rect", "Max_Tx_Depth", "Partition_Subsize", "Subsampled_Size",
    "Split_Tx_Size", "Tx_Size_Sqr", "Tx_Size_Sqr_Up", "Tx_Width", "Tx_Height",
    "Tx_Width_Log2", "Tx_Height_Log2", "Adjusted_Tx_Size",
]
MODES = [
    "Intra_Mode_Context", "Mode_To_Txfm", "Filter_Intra_Mode_To_Intra_Dir",
    "Tx_Type_In_Set_Intra", "Tx_Type_Intra_Inv_Set1", "Tx_Type_Intra_Inv_Set2",
    "Tx_Type_In_Set_Inter", "Tx_Type_Inter_Inv_Set1", "Tx_Type_Inter_Inv_Set2",
    "Tx_Type_Inter_Inv_Set3",
]
PALETTE = ["Palette_Color_Context", "Palette_Color_Hash_Multipliers"]
COEFFS = [
    "Coeff_Base_Ctx_Offset", "Coeff_Base_Pos_Ctx_Offset", "Mag_Ref_Offset_With_Tx_Class",
    "Sig_Ref_Diff_Offset",
]
SCAN_SIZES = ["4x4", "4x8", "8x4", "8x8", "8x16", "16x8", "16x16", "4x16", "16x4"]
SCANS = (
    [f"{kind}_Scan_{size}" for size in SCAN_SIZES for kind in ("Default", "Mrow", "Mcol")]
    + [f"Default_Scan_{size}" for size in ("16x32", "32x16", "32x32", "8x32", "32x8")]
)
RESTORATION = [
    "Wiener_Taps_Mid", "Wiener_Taps_Min", "Wiener_Taps_Max", "Wiener_Taps_K",
    "Sgrproj_Xqd_Mid", "Sgrproj_Xqd_Min", "Sgrproj_Xqd_Max", "Sgr_Params",
]
RECONSTRUCTION = ["Dc_Qlookup", "Ac_Qlookup", "Qm_Offset", "Quantizer_Matrix", "Mode_To_Angle"]
FILTERS = ["Cdef_Uv_Dir"]
INTER = ["Size_Group", "Wedge_Bits", "Compound_Mode_Ctx_Map", "Div_Mult"]
TABLES = GEOMETRY + MODES + PALETTE + COEFFS + SCANS + RESTORATION + RECONSTRUCTION + FILTERS + INTER

# The tables of the pixel kernels (crates/coreav-kernels-av1/src/tables.rs).
KERNEL_TABLES = (
    ["Cos128_Lookup", "Transform_Row_Shift", "Dr_Intra_Derivative", "Intra_Filter_Taps", "Intra_Edge_Kernel"]
    + [f"Sm_Weights_Tx_{n}x{n}" for n in (4, 8, 16, 32, 64)]
    + ["Subpel_Filters"]
    + ["Div_Table", "Cdef_Pri_Taps", "Cdef_Sec_Taps", "Cdef_Directions"]
    + ["Upscale_Filter"]
    + ["Gaussian_Sequence"]
    + ["Wedge_Master_Oblique_Odd", "Wedge_Master_Oblique_Even", "Wedge_Master_Vertical", "Wedge_Codebook"]
    + ["Ii_Weights_1d", "Quant_Dist_Weight", "Quant_Dist_Lookup"]
    + ["Warped_Filters", "Div_Lut"]
    + [f"Obmc_Mask_{n}" for n in (2, 4, 8, 16, 32)]
)
KERNEL_CONSTANTS = [
    "INTRA_FILTER_SCALE_BITS", "INTRA_EDGE_TAPS", "FILTER_BITS",
    "SUPERRES_SCALE_BITS", "SUPERRES_SCALE_MASK", "SUPERRES_EXTRA_BITS", "SUPERRES_FILTER_TAPS",
    "SUPERRES_FILTER_OFFSET", "MASK_MASTER_SIZE", "MAX_SB_SIZE", "MAX_FRAME_DISTANCE",
    "SGRPROJ_RST_BITS", "SGRPROJ_PRJ_BITS", "SGRPROJ_MTABLE_BITS", "SGRPROJ_RECIP_BITS", "SGRPROJ_SGR_BITS",
    "WARPEDMODEL_PREC_BITS", "WARPEDPIXEL_PREC_SHIFTS", "WARPEDDIFF_PREC_BITS", "WARP_PARAM_REDUCE_BITS",
    "DIV_LUT_BITS", "DIV_LUT_PREC_BITS", "LS_MV_MAX", "WARPEDMODEL_TRANS_CLAMP",
    "WARPEDMODEL_NONDIAGAFFINE_CLAMP",
]
# Constants the specification gives in a table of two columns, Symbol and
# Value, beside the process that uses them (the inverse ADST4 process).
SYMBOL_VALUES = ["SINPI_1_9", "SINPI_2_9", "SINPI_3_9", "SINPI_4_9"]
# The same for the geometric mask directions, beside the process of section 7.11.3.11.
WEDGE_DIRECTIONS = ["WEDGE_HORIZONTAL", "WEDGE_VERTICAL", "WEDGE_OBLIQUE27", "WEDGE_OBLIQUE63",
                    "WEDGE_OBLIQUE117", "WEDGE_OBLIQUE153"]

# The element type of tables that must share one: every scan is read through
# one slice type, and the restoration limits take part in signed arithmetic.
TYPES = {**{name: "u16" for name in SCANS}, **{name: "i32" for name in RESTORATION}}

# Tables whose text in the pinned page leaves out commas between entries on
# separate lines, with the number of commas left out. A comma is restored
# there only, and only as many as listed.
MISSING_COMMAS = {"Split_Tx_Size": 1}

CONSTANTS = [
    # Block sizes (6.10.4) and partitions (6.10.4).
    "BLOCK_INVALID", "BLOCK_4X4", "BLOCK_8X8", "BLOCK_64X64", "BLOCK_128X128",
    "PARTITION_NONE", "PARTITION_HORZ", "PARTITION_VERT", "PARTITION_SPLIT", "PARTITION_HORZ_A",
    "PARTITION_HORZ_B", "PARTITION_VERT_A", "PARTITION_VERT_B", "PARTITION_HORZ_4",
    "PARTITION_VERT_4",
    # Transform sizes, sets, types and classes.
    "TX_4X4", "TX_16X16", "TX_32X32", "TX_64X64", "TX_16X32", "TX_32X16",
    "TX_16X64", "TX_64X16", "TX_SIZES", "TX_SIZES_ALL", "MAX_VARTX_DEPTH", "TX_SET_DCTONLY",
    "TX_SET_INTRA_1", "TX_SET_INTRA_2", "TX_SET_INTER_1", "TX_SET_INTER_2", "TX_SET_INTER_3",
    "DCT_DCT", "IDTX", "V_DCT", "H_DCT", "V_ADST", "H_ADST", "V_FLIPADST", "H_FLIPADST",
    "TX_CLASS_2D", "TX_CLASS_HORIZ", "TX_CLASS_VERT",
    # Intra modes.
    "DC_PRED", "V_PRED", "D67_PRED", "UV_CFL_PRED", "CFL_SIGN_ZERO",
    # Palettes.
    "PALETTE_COLORS", "PALETTE_NUM_NEIGHBORS",
    # Inter modes, reference frames, motion vectors and intra block copy.
    "GLOBALMV", "NEWMV", "NEAREST_NEWMV", "NEW_NEARESTMV", "NEAR_NEWMV", "NEW_NEARMV",
    "GLOBAL_GLOBALMV", "NEW_NEWMV", "INTRA_FRAME",
    "TRANSLATION", "WARPEDMODEL_PREC_BITS", "MAX_REF_MV_STACK_SIZE", "REF_CAT_LEVEL", "MV_BORDER",
    "MV_INTRABC_CONTEXT", "MV_CLASS_0", "CLASS0_SIZE", "INTRABC_DELAY_PIXELS", "INTRABC_DELAY_SB64",
    # Coefficients.
    "NUM_BASE_LEVELS", "COEFF_BASE_RANGE", "BR_CDF_SIZE", "SIG_COEF_CONTEXTS",
    "SIG_COEF_CONTEXTS_EOB", "SIG_REF_DIFF_OFFSET_NUM",
    # Segmentation, deltas and filters.
    "SEG_LVL_SKIP", "SEG_LVL_ALT_LF_Y_V", "NEARESTMV", "DELTA_Q_SMALL", "DELTA_LF_SMALL", "MAX_LOOP_FILTER",
    "FRAME_LF_COUNT", "RESTORE_NONE", "RESTORE_WIENER", "RESTORE_SGRPROJ", "SUPERRES_NUM",
    "SGRPROJ_PARAMS_BITS", "SGRPROJ_PRJ_SUBEXP_K", "SGRPROJ_PRJ_BITS", "MI_SIZE",
    # Reconstruction: transform sizes, intra modes, angles and CFL signs.
    "TX_32X64", "TX_64X32", "SMOOTH_PRED", "SMOOTH_V_PRED", "SMOOTH_H_PRED", "PAETH_PRED",
    "ANGLE_STEP", "MAX_ANGLE_DELTA", "CFL_SIGN_NEG", "H_PRED",
    "II_DC_PRED", "II_V_PRED", "II_H_PRED", "II_SMOOTH_PRED",
    # Motion vector scaling.
    "REF_SCALE_SHIFT", "SUBPEL_BITS", "SCALE_SUBPEL_BITS",
    # Inter frames: modes, reference frames, motion fields, motion modes and
    # compound types.
    "NEARMV", "NEAREST_NEARESTMV", "NEAR_NEARMV", "LAST_FRAME", "LAST2_FRAME",
    "LAST3_FRAME", "GOLDEN_FRAME", "BWDREF_FRAME", "ALTREF2_FRAME", "ALTREF_FRAME",
    "COMPOUND_REFERENCE", "SIMPLE", "OBMC", "LOCALWARP", "COMPOUND_WEDGE", "COMPOUND_DIFFWTD",
    "COMPOUND_AVERAGE", "COMPOUND_INTRA", "COMPOUND_DISTANCE", "MAX_FRAME_DISTANCE", "MFMV_STACK_SIZE", "MAX_OFFSET_WIDTH",
    "MAX_OFFSET_HEIGHT", "COMP_NEWMV_CTXS", "SEG_LVL_REF_FRAME", "SEG_LVL_GLOBALMV",
    "LEAST_SQUARES_SAMPLES_MAX", "BLOCK_32X32", "SWITCHABLE", "MI_SIZE_LOG2", "EIGHTTAP",
    "BILINEAR",
]


def declarations(code):
    """Every table declaration of the code blocks: name -> (dimension text, initializer text)."""
    text = "\n".join(re.sub(r"//[^\n]*", "", re.sub(r"/\*.*?\*/", "", block, flags=re.S)) for block in code)
    out = {}
    for m in re.finditer(r"\b([A-Z][A-Za-z0-9_]*)\s*((?:\[[^\]]*\]\s*)+)=\s*\{", text):
        start = m.end() - 1
        depth = 0
        for end in range(start, len(text)):
            depth += {"{": 1, "}": -1}.get(text[end], 0)
            if depth == 0:
                break
        else:
            fail(f"{m.group(1)}: unbalanced braces")
        out.setdefault(m.group(1), []).append((m.group(2), text[start:end + 1]))
    return out


def restore_commas(name, body):
    want = MISSING_COMMAS.get(name, 0)
    fixed, count = re.subn(r"(\w)([ \t]*\n\s*)(?=\w)", r"\1,\2", body)
    if count != want:
        fail(f"{name}: {count} entries without a comma between them, {want} expected")
    return fixed


def table(name, decls, names):
    found = decls.get(name)
    if not found:
        fail(f"{name}: no declaration")
    if len(found) > 1:
        fail(f"{name} declared {len(found)} times")
    dims_text, body = found[0]
    dims = [gen_cdfs.evaluate(d, names) for d in re.findall(r"\[([^\]]*)\]", dims_text)]
    body = restore_commas(name, body)
    values = initializer(body, names)
    shape_check(name, values, dims)
    return dims, values


def flat(values):
    if isinstance(values, int):
        return [values]
    return [x for v in values for x in flat(v)]


def scan_checks(tables, rows):
    for name in SCANS:
        w, h = (int(x) for x in name.rsplit("_", 1)[1].split("x"))
        dims, values = tables[name]
        if dims != [w * h] or sorted(values) != list(range(w * h)):
            fail(f"{name} is not an ordering of the {w * h} positions of a {w}x{h} block")
    pairs = 0
    for row in rows:
        if len(row) == 2 and "_Scan_" in row[0] and "_Scan_" in row[1]:
            a, b = row
            if a not in tables or b not in tables:
                continue
            w, h = (int(x) for x in a.rsplit("_", 1)[1].split("x"))
            ta, tb = tables[a][1], tables[b][1]
            for pos in range(w * h):
                if (ta[pos] % w, ta[pos] // w) != (tb[pos] // h, tb[pos] % h):
                    fail(f"{a} and {b} are listed as transposes but are not")
            pairs += 1
    if pairs < 10:
        fail(f"only {pairs} transposed scan pairs were checked")


def rust_type(name, values):
    lo, hi = min(flat(values)), max(flat(values))
    if name in TYPES:
        return TYPES[name]
    for t, a, b in (("u8", 0, 255), ("i8", -128, 127), ("u16", 0, 65535), ("i16", -32768, 32767)):
        if a <= lo and hi <= b:
            return t
    return "i32"


def rust_dims(t, dims):
    for d in reversed(dims):
        t = f"[{t}; {d}]"
    return t


def rust_values(values, indent):
    if isinstance(values[0], int):
        items = [str(v) for v in values]
        if len(items) <= 16:
            return "[" + ", ".join(items) + "]"
        pad = " " * (indent + 4)
        lines = [pad + ", ".join(items[i:i + 16]) + "," for i in range(0, len(items), 16)]
        return "[\n" + "\n".join(lines) + "\n" + " " * indent + "]"
    pad = " " * (indent + 4)
    inner = ",\n".join(pad + rust_values(v, indent + 4) for v in values)
    return "[\n" + inner + ",\n" + " " * indent + "]"


def symbol_values(rows, wanted):
    """The constants `wanted`, each from the one row of a two-column table
    that names it."""
    found = {}
    for row in rows:
        if len(row) == 2 and row[0] in wanted and re.fullmatch(r"-?\d+", row[1]):
            found.setdefault(row[0], set()).add(int(row[1]))
    for name in wanted:
        if len(found.get(name, ())) != 1:
            fail(f"{name}: {len(found.get(name, ()))} values in the symbol tables, 1 expected")
    return {name: found[name].pop() for name in wanted}


HEADER = [
    "// @generated by crates/coreav-av1/tools/gen_tables.py from the AV1 Bitstream & Decoding",
    "// Process Specification (version 1.0.0 with Errata 1), HTML sha256",
]
DOCS = {
    "decoder": [
        "//! The specification's constants and lookup tables that tile decoding and",
        "//! reconstruction read: block and transform geometry, mode and transform",
        "//! type mappings, the palette color contexts, the coefficient context",
        "//! offsets, the scans, the loop restoration limits, the quantizer lookups",
        "//! and matrices, the intra prediction angles and the CDEF chroma directions.",
    ],
    "kernels": [
        "//! The specification's constants and lookup tables that the inverse",
        "//! transforms, the intra predictors, block inter prediction with its",
        "//! compound and inter-intra masks, the in-loop filters, superres",
        "//! upscaling and film grain synthesis read.",
    ],
}


def render(tables, constants, names, spec_sha, doc):
    out = []
    w = out.append
    out += HEADER
    w(f"// {spec_sha}. Do not edit by hand.")
    w("")
    out += DOCS[doc]
    w("")
    for name in constants:
        if name not in names:
            fail(f"constant {name} has no value")
        w(f"/// `{name}`.")
        kind = "i32" if name in SYMBOL_VALUES else "usize"
        w(f"pub(crate) const {name}: {kind} = {names[name]};")
    for name, (dims, values) in tables.items():
        w("")
        w(f"/// `{name}`.")
        w("#[rustfmt::skip]")
        w(f"pub(crate) static {name.upper()}: {rust_dims(rust_type(name, values), dims)} = {rust_values(values, 0)};")
    return "\n".join(out) + "\n"


def emit(path, text, check, count):
    if check:
        try:
            with open(path, encoding="utf-8") as f:
                current = f.read()
        except FileNotFoundError:
            current = None
        if current != text:
            fail(f"{path} is not what the specification gives; rerun without --check")
        print(f"{path}: {count} match the specification")
    else:
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)
        print(f"wrote {path}: {count}")


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--spec", required=True, help=f"the HTML page of {gen_cdfs.SPEC_URL}")
    ap.add_argument("--out", required=True)
    ap.add_argument("--kernels-out", required=True)
    ap.add_argument("--check", action="store_true", help="compare with the outputs instead of writing them")
    args = ap.parse_args()
    with open(args.spec, "rb") as f:
        raw = f.read()
    sha = hashlib.sha256(raw).hexdigest()
    if sha != gen_cdfs.SPEC_SHA256:
        fail(f"{args.spec} has sha256 {sha}, not the pinned {gen_cdfs.SPEC_SHA256}")
    spec = gen_cdfs.Spec()
    spec.feed(raw.decode("utf-8"))
    spec.close()
    names = gen_cdfs.constants(spec.tables)
    rows = [row for rows in spec.tables for row in rows]
    names.update(symbol_values(rows, SYMBOL_VALUES + WEDGE_DIRECTIONS))
    decls = declarations(spec.code)
    tables = {name: table(name, decls, names) for name in TABLES}
    scan_checks(tables, rows)
    kernel_tables = {name: table(name, decls, names) for name in KERNEL_TABLES}
    emit(args.out, render(tables, CONSTANTS, names, sha, "decoder"), args.check,
         f"{len(tables)} tables and {len(CONSTANTS)} constants")
    kernel_constants = KERNEL_CONSTANTS + WEDGE_DIRECTIONS + SYMBOL_VALUES
    emit(args.kernels_out, render(kernel_tables, kernel_constants, names, sha, "kernels"), args.check,
         f"{len(kernel_tables)} tables and {len(kernel_constants)} constants")


if __name__ == "__main__":
    main()
