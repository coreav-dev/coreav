#!/usr/bin/env python3
"""Generate crates/coreav-av1/src/cdf.rs from the AV1 specification.

The specification is the AV1 Bitstream & Decoding Process Specification,
version 1.0.0 with Errata 1, as published at
https://aomediacodec.github.io/av1-spec/ (the HTML page, pinned by its
SHA-256 below; it is not committed). Everything in the output is read from
its text:

- the default CDF tables of section 9.4, each found by its declaration in
  the specification's C-like notation, its dimensions resolved with the
  constants of section 3, its braces checked to nest exactly as those
  dimensions say, and each innermost array checked to be a CDF (values that
  never decrease up to 32768, then a symbol count of 0);
- the frame's CDF arrays, read from the semantics of init_non_coeff_cdfs
  and init_coeff_cdfs (section 6.8.2): each array's name, the default it is
  copied from and the dimensions it adds, and init_coeff_cdfs's base_q_idx
  thresholds. The list the initialization process for the symbol decoder
  (section 8.2.2) copies must name the same arrays, in any order, and every default table
  must be used.

No table is typed by hand, and nothing comes from another implementation.

    python3 -I crates/coreav-av1/tools/gen_cdfs.py --spec av1-spec.html \\
        --out crates/coreav-av1/src/cdf.rs [--check]

With --check the file is compared, not written, and any difference fails
(.github/workflows/av1-conformance.yml).
"""
import argparse
import hashlib
import html.parser
import re
import sys

SPEC_URL = "https://aomediacodec.github.io/av1-spec/"
SPEC_SHA256 = "acf58a3fdb82a85e25aa7fe19b8fe2a5ccc02884d0e852f2fc9b05ba7aa49609"

# The one default table the frame's arrays do not copy: the initialization
# process for the symbol decoder copies it into each tile's arrays itself.
TILE_ONLY = "Default_Intra_Frame_Y_Mode_Cdf"


class Spec(html.parser.HTMLParser):
    """The page's code blocks, paragraphs and tables, as text."""

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.code = []
        self.paragraphs = []
        self.tables = []
        self._pre = None
        self._p = None
        self._row = None
        self._cell = None
        self._skip = 0

    def handle_starttag(self, tag, attrs):
        if tag in ("script", "style"):
            self._skip += 1
        elif tag == "pre":
            self._pre = []
        elif tag == "p" and self._pre is None:
            self._p = []
        elif tag == "table":
            self.tables.append([])
        elif tag == "tr":
            self._row = []
        elif tag in ("td", "th") and self._row is not None:
            self._cell = []

    def handle_endtag(self, tag):
        if tag in ("script", "style"):
            self._skip -= 1
        elif tag == "pre" and self._pre is not None:
            self.code.append("".join(self._pre))
            self._pre = None
        elif tag == "p" and self._p is not None:
            self.paragraphs.append(" ".join("".join(self._p).split()))
            self._p = None
        elif tag in ("td", "th") and self._cell is not None:
            self._row.append(" ".join("".join(self._cell).split()))
            self._cell = None
        elif tag == "tr" and self._row is not None and self.tables:
            self.tables[-1].append(self._row)
            self._row = None

    def handle_data(self, data):
        if self._skip:
            return
        for sink in (self._pre, self._p, self._cell):
            if sink is not None:
                sink.append(data)


def fail(message):
    sys.exit(f"gen_cdfs: {message}")


def constants(tables):
    """The values names stand for: the symbolic constants of section 3, with
    those section 3 gives as an expression of others, such as
    SUPERRES_FILTER_SHIFTS, and the named values of tables whose last column
    is "Name of" a variable, such as FrameRestorationType's. A name given two
    values is left out."""
    values = {}
    expressions = {}
    for rows in tables:
        for row in rows:
            if len(row) == 3 and re.fullmatch(r"[A-Z][A-Z0-9_]*", row[0]) and re.fullmatch(r"-?\d+", row[1]):
                values.setdefault(row[0], set()).add(int(row[1]))
            elif len(row) == 3 and re.fullmatch(r"[A-Z][A-Z0-9_]*", row[0]) and re.fullmatch(r"[A-Z0-9_ ()<+*-]+", row[1]):
                expressions.setdefault(row[0], set()).add(row[1])
        if rows and len(rows[0]) >= 2 and rows[0][-1].startswith("Name of "):
            for row in rows[1:]:
                if len(row) == len(rows[0]) and re.fullmatch(r"[A-Z][A-Z0-9_]*", row[-1]) and re.fullmatch(r"-?\d+", row[-2]):
                    values.setdefault(row[-1], set()).add(int(row[-2]))
    out = {name: v.pop() for name, v in values.items() if len(v) == 1}
    pending = {name: e.pop() for name, e in expressions.items() if len(e) == 1 and name not in values}
    while pending:
        ready = {name: e for name, e in pending.items()
                 if all(t in out for t in re.findall(r"[A-Za-z_]\w*", e))}
        if not ready:
            break
        for name, e in ready.items():
            out[name] = evaluate(e, out)
            del pending[name]
    if len(out) < 100:
        fail(f"only {len(out)} constants found")
    return out


def evaluate(expr, names):
    """An integer expression of the notation: numbers, names, + - * << and parentheses."""
    tokens = re.findall(r"\d+|[A-Za-z_]\w*|<<|\S", expr)
    pos = 0

    def peek():
        return tokens[pos] if pos < len(tokens) else None

    def take():
        nonlocal pos
        if pos >= len(tokens):
            fail(f"truncated expression {expr!r}")
        pos += 1
        return tokens[pos - 1]

    def atom():
        t = take()
        if t == "(":
            v = shift()
            if take() != ")":
                fail(f"unbalanced expression {expr!r}")
            return v
        if t == "-":
            return -atom()
        if t.isdigit():
            return int(t)
        if t in names:
            return names[t]
        fail(f"unknown name {t!r} in {expr!r}")

    def mul():
        v = atom()
        while peek() == "*":
            take()
            v *= atom()
        return v

    def add():
        v = mul()
        while peek() in ("+", "-"):
            v = v + mul() if take() == "+" else v - mul()
        return v

    def shift():
        v = add()
        while peek() == "<<":
            take()
            v <<= add()
        return v

    value = shift()
    if peek() is not None:
        fail(f"trailing tokens in {expr!r}")
    return value


def initializer(body, names=None):
    """A brace initializer as nested lists of integers, whose entries may use
    `names`. A trailing comma is allowed."""
    tokens = [t.strip() for t in re.findall(r"[{},]|[^{},]+", body) if t.strip()]
    pos = 0

    def value():
        nonlocal pos
        if pos >= len(tokens):
            fail("a table ends early")
        t = tokens[pos]
        pos += 1
        if t != "{":
            return evaluate(t, names or {})
        items = []
        while True:
            if pos >= len(tokens):
                fail("a table ends early")
            if tokens[pos] == "}":
                pos += 1
                return items
            items.append(value())
            if pos < len(tokens) and tokens[pos] == ",":
                pos += 1
            elif pos >= len(tokens) or tokens[pos] != "}":
                fail("expected , or } in a table")

    out = value()
    if pos != len(tokens):
        fail("text after a table")
    return out


def shape_check(name, values, dims):
    if not dims:
        if not isinstance(values, int):
            fail(f"{name}: a list where a number belongs")
        return
    if not isinstance(values, list) or len(values) != dims[0]:
        got = len(values) if isinstance(values, list) else "a number"
        fail(f"{name}: {got} entries where {dims[0]} belong")
    for v in values:
        shape_check(name, v, dims[1:])


def leaves(values):
    if isinstance(values[0], int):
        yield values
    else:
        for v in values:
            yield from leaves(v)


def cdf_check(name, values):
    for cdf in leaves(values):
        if len(cdf) < 3 or cdf[-1] != 0 or cdf[-2] != 32768:
            fail(f"{name}: {cdf} does not end with 32768 and a count of 0")
        body = cdf[:-1]
        if body[0] < 0 or any(b < a for a, b in zip(body, body[1:])):
            fail(f"{name}: {cdf} decreases")


def default_tables(code, names):
    """Every Default_*_Cdf declaration of the code blocks: name -> (dims, values)."""
    text = "\n".join(code)
    out = {}
    for m in re.finditer(r"\b(Default_\w+_Cdf)\s*((?:\[[^\]]*\]\s*)+)=\s*\{", text):
        name = m.group(1)
        dims = [evaluate(d, names) for d in re.findall(r"\[([^\]]*)\]", m.group(2))]
        start = m.end() - 1
        depth = 0
        for end in range(start, len(text)):
            depth += {"{": 1, "}": -1}.get(text[end], 0)
            if depth == 0:
                break
        else:
            fail(f"{name}: unbalanced braces")
        values = initializer(text[start:end + 1])
        shape_check(name, values, dims)
        cdf_check(name, values)
        if name in out:
            fail(f"{name} declared twice")
        out[name] = (dims, values)
    return out


INIT = re.compile(
    r"(\w+Cdf)((?:\[ \w+ \])*) is set to a copy of (Default_\w+_Cdf)(\[ idx \])?"
    r"(?: for (\w+) = 0\.\.(\w+)-1(?: and (\w+) = 0\.\.(\d+))?)?\.?"
)


def frame_arrays(paragraphs, names, tables):
    """The frame's CDF arrays in the order of the semantics, and the base_q_idx thresholds."""
    def find(prefix):
        for i, p in enumerate(paragraphs):
            if p.startswith(prefix):
                return i
        fail(f"no paragraph starts with {prefix!r}")

    first = find("init_non_coeff_cdfs is a function call")
    coeff = find("init_coeff_cdfs( ) is a function call")
    end = find("load_cdfs( ctx ) is a function call")
    out = []
    thresholds = []
    last_idx = None
    for i in range(first + 1, end):
        p = paragraphs[i]
        if i == coeff:
            continue
        if i > coeff:
            t = re.fullmatch(r"(?:Otherwise, )?[Ii]f base_q_idx is less than or equal to (\d+), idx is set equal to (\d+)\.", p)
            if t:
                if int(t.group(2)) != len(thresholds):
                    fail(f"init_coeff_cdfs: idx {t.group(2)} out of order")
                thresholds.append(int(t.group(1)))
                continue
            t = re.fullmatch(r"Otherwise, idx is set equal to (\d+)\.", p)
            if t:
                last_idx = int(t.group(1))
                continue
            if p in ("The variable idx is derived as follows:",
                     "The cumulative distribution function arrays are reset to default values as follows:"):
                continue
        m = INIT.fullmatch(p)
        if not m:
            fail(f"unrecognized sentence in the CDF semantics: {p!r}")
        array, subscripts, default, by_idx, v1, n1, v2, n2 = m.groups()
        if default not in tables:
            fail(f"{array} copies {default}, which has no table")
        if (i > coeff) != bool(by_idx):
            fail(f"{array}: only init_coeff_cdfs selects by idx")
        loops = [(v, n) for v, n in ((v1, n1), (v2, n2)) if v]
        if re.findall(r"\[ (\w+) \]", subscripts) != [v for v, _ in loops]:
            fail(f"{array}: its subscripts and loops differ")
        added = []
        for _, n in loops:
            if n in names:
                added.append(names[n])
            elif n.isdigit():
                added.append(int(n) + 1)
            else:
                fail(f"{array}: unknown bound {n}")
        dims, _ = tables[default]
        if by_idx:
            if dims[0] != names["COEFF_CDF_Q_CTXS"]:
                fail(f"{default}: its first dimension is not COEFF_CDF_Q_CTXS")
            dims = dims[1:]
        if any(a == array for a, *_ in out):
            fail(f"{array} set twice")
        out.append((array, default, added, dims, bool(by_idx)))
    if len(thresholds) != names["COEFF_CDF_Q_CTXS"] - 1 or last_idx != len(thresholds):
        fail("init_coeff_cdfs: the base_q_idx thresholds were not found")
    if thresholds != sorted(thresholds) or thresholds[-1] >= 255:
        fail("init_coeff_cdfs: the base_q_idx thresholds do not increase")
    return out, thresholds


def tile_arrays(paragraphs):
    """The arrays the initialization process for the symbol decoder copies, without the Tile prefix."""
    for start, p in enumerate(paragraphs):
        if p.endswith("This copying produces the following arrays:"):
            break
    else:
        fail("the list of the symbol decoder's tile arrays was not found")
    out = []
    for p in paragraphs[start + 1:]:
        m = re.fullmatch(r"Tile(\w+Cdf)(?:\[ i \] for i = 0\.\.\w+-1)?", p)
        if not m:
            break
        out.append(m.group(1))
    return out


def snake(name):
    stem = name[: -len("Cdf")]
    words = re.findall(r"\d+x\d+|[A-Z][a-z]+(?=\d+x\d)|[A-Z]\d+|[A-Z]+(?=[A-Z][a-z]|\d|$)|[A-Z][a-z]+\d*|\d+", stem)
    if "".join(words) != stem:
        fail(f"cannot split {name} into words")
    return "_".join(w.lower() for w in words)


def rust_type(dims):
    t = "u16"
    for d in reversed(dims):
        t = f"[{t}; {d}]"
    return t


def rust_values(values, indent):
    if isinstance(values[0], int):
        return "[" + ", ".join(str(v) for v in values) + "]"
    pad = " " * (indent + 4)
    inner = ",\n".join(pad + rust_values(v, indent + 4) for v in values)
    return "[\n" + inner + ",\n" + " " * indent + "]"


def render(tables, arrays, thresholds, spec_sha):
    out = []
    w = out.append
    w("// @generated by crates/coreav-av1/tools/gen_cdfs.py from the AV1 Bitstream & Decoding")
    w("// Process Specification (version 1.0.0 with Errata 1), HTML sha256")
    w(f"// {spec_sha}. Do not edit by hand.")
    w("")
    w("//! The default CDF tables (section 9.4) and the frame's CDF arrays as the")
    w("//! semantics of `init_non_coeff_cdfs` and `init_coeff_cdfs` (section 6.8.2)")
    w("//! name them. A CDF array holds its `N` cumulative values, the last one")
    w("//! 32768, then the count of symbols decoded with it (section 8.2.6).")
    for name, (dims, values) in tables.items():
        w("")
        w(f"/// `{name}`.")
        w("#[rustfmt::skip]")
        w(f"pub(crate) static {name.upper()}: {rust_type(dims)} = {rust_values(values, 0)};")
    w("")
    w("/// The frame's CDF arrays: those `init_non_coeff_cdfs` and `init_coeff_cdfs`")
    w("/// set, `save_cdfs` and `load_cdfs` move, and the symbol decoder copies into")
    w("/// each tile's arrays.")
    w("#[derive(Clone, Debug, PartialEq, Eq)]")
    w("pub(crate) struct Cdfs {")
    for array, _, added, dims, _ in arrays:
        w(f"    /// `{array}`.")
        w(f"    pub(crate) {snake(array)}: {rust_type(added + dims)},")
    w("}")
    w("")
    w("impl Cdfs {")
    w("    /// The arrays after `init_non_coeff_cdfs( )` and `init_coeff_cdfs( )`")
    w("    /// for `base_q_idx`.")
    w("    pub(crate) fn new(base_q_idx: u8) -> Cdfs {")
    w("        Cdfs {")
    for array, default, added, _, by_idx in arrays:
        value = f"by_q_ctx(&{default.upper()}, base_q_idx)" if by_idx else default.upper()
        for n in reversed(added):
            value = f"[{value}; {n}]"
        w(f"            {snake(array)}: {value},")
    w("        }")
    w("    }")
    w("")
    w("    /// Calls `f` on each CDF array.")
    w("    pub(crate) fn for_each_mut(&mut self, mut f: impl FnMut(&mut [u16])) {")
    for array, _, added, dims, _ in arrays:
        depth = len(added) + len(dims) - 1
        field = f"self.{snake(array)}"
        if depth == 0:
            w(f"        f(&mut {field});")
        else:
            chain = f"{field}.iter_mut()" + ".flatten()" * (depth - 1)
            w(f"        for cdf in {chain} {{")
            w("            f(cdf);")
            w("        }")
    w("    }")
    w("}")
    w("")
    w("/// The table of `idx` in `init_coeff_cdfs`, which `base_q_idx` selects.")
    w("fn by_q_ctx<T: Copy>(table: &[T; 4], base_q_idx: u8) -> T {")
    w("    let [q0, q1, q2, q3] = table;")
    w("    *match base_q_idx {")
    lo = 0
    for i, t in enumerate(thresholds):
        w(f"        {lo}..={t} => q{i},")
        lo = t + 1
    w(f"        _ => q{len(thresholds)},")
    w("    }")
    w("}")
    return "\n".join(out) + "\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--spec", required=True, help=f"the HTML page of {SPEC_URL}")
    ap.add_argument("--out", required=True)
    ap.add_argument("--check", action="store_true", help="compare with --out instead of writing it")
    args = ap.parse_args()
    with open(args.spec, "rb") as f:
        raw = f.read()
    sha = hashlib.sha256(raw).hexdigest()
    if sha != SPEC_SHA256:
        fail(f"{args.spec} has sha256 {sha}, not the pinned {SPEC_SHA256}")
    spec = Spec()
    spec.feed(raw.decode("utf-8"))
    spec.close()
    names = constants(spec.tables)
    if names.get("COEFF_CDF_Q_CTXS") != 4:
        fail("COEFF_CDF_Q_CTXS is not 4")
    tables = default_tables(spec.code, names)
    arrays, thresholds = frame_arrays(spec.paragraphs, names, tables)
    used = {default for _, default, *_ in arrays} | {TILE_ONLY}
    if set(tables) != used:
        fail(f"tables without a use: {sorted(set(tables) - used)}; uses without a table: {sorted(used - set(tables))}")
    tile = tile_arrays(spec.paragraphs)
    if len(tile) != len(set(tile)) or set(tile) != {array for array, *_ in arrays}:
        fail("the symbol decoder's tile arrays differ from the frame's arrays")
    text = render(tables, arrays, thresholds, sha)
    if args.check:
        try:
            with open(args.out, encoding="utf-8") as f:
                current = f.read()
        except FileNotFoundError:
            current = None
        if current != text:
            fail(f"{args.out} is not what the specification gives; rerun without --check")
        print(f"{args.out}: {len(tables)} default tables and {len(arrays)} frame arrays match the specification")
    else:
        with open(args.out, "w", encoding="utf-8") as f:
            f.write(text)
        print(f"wrote {args.out}: {len(tables)} default tables, {len(arrays)} frame arrays")


if __name__ == "__main__":
    main()
