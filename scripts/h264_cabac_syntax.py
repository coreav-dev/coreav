#!/usr/bin/env python3
"""Reads CABAC slice data of I, P and B slices (Rec. ITU-T H.264 (08/2024)
clauses 7.3.4, 7.3.5 and 9.3) as the native H.264 encoder writes it: frame
macroblocks of 8-bit 4:2:0 pictures, one reference picture in each list, no
I_PCM, an 8x8 transform in inter macroblocks only, a fixed QP, and B macroblocks that are skipped,
direct or one 16x16 partition. It is written from the specification for the
conformance checks, which also decode every stream with three decoders; it
returns what those checks need of each macroblock (its type, partitions,
motion-vector count and the bits clause A.3.1 counts for it), not samples.

The context initialisation values, rangeTabLPS and the state transitions
come from crates/coreav-tables-h264/src/tables.rs, which a generator reads
from the specification's own tables.
"""
import pathlib
import re

ROOT = pathlib.Path(__file__).resolve().parents[1]
TABLES = ROOT / 'crates/coreav-tables-h264/src/tables.rs'
CONTEXTS = 460
RAW_MB_BITS = 3072
P_TYPES = ('P_L0_16x16', 'P_L0_16x8', 'P_L0_8x16', 'P_8x8')
P_PARTS = (((0, 0, 4, 4),), ((0, 0, 4, 2), (0, 2, 4, 2)), ((0, 0, 2, 4), (2, 0, 2, 4)),
           ((0, 0, 2, 2), (2, 0, 2, 2), (0, 2, 2, 2), (2, 2, 2, 2)))
SUB_PARTS = (((0, 0, 2, 2),), ((0, 0, 2, 1), (0, 1, 2, 1)), ((0, 0, 1, 2), (1, 0, 1, 2)),
             ((0, 0, 1, 1), (1, 0, 1, 1), (0, 1, 1, 1), (1, 1, 1, 1)))
# Table 9-34: ctxIdxOffset by syntax element.
SKIP, MB_TYPE_I, MB_TYPE_P, MB_TYPE_P_INTRA, SUB_MB_TYPE_P = 11, 3, 14, 17, 21
SKIP_B, MB_TYPE_B, MB_TYPE_B_INTRA = 24, 27, 32
_B_LISTS = {'L0': (0,), 'L1': (1,), 'Bi': (0, 1)}
# B mb_type 1 to 21 (Table 7-14): the name, the partition shape as an index of
# P_PARTS, and the reference lists of each partition.
B_TYPES = tuple((f'B_{a}_16x16', 0, (_B_LISTS[a],)) for a in ('L0', 'L1', 'Bi')) + tuple(
    (f'B_{a}_{b}_{size}', shape, (_B_LISTS[a], _B_LISTS[b]))
    for a, b in (('L0', 'L0'), ('L1', 'L1'), ('L0', 'L1'), ('L1', 'L0'), ('L0', 'Bi'), ('L1', 'Bi'),
                 ('Bi', 'L0'), ('Bi', 'L1'), ('Bi', 'Bi'))
    for size, shape in (('16x8', 1), ('8x16', 2)))
# Table 9-37: the bin string of each B slice mb_type, None for the intra prefix.
B_BINS = {'0': 0, '100': 1, '101': 2, '110000': 3, '110001': 4, '110010': 5, '110011': 6, '110100': 7,
          '110101': 8, '110110': 9, '110111': 10, '111110': 11, '1110000': 12, '1110001': 13, '1110010': 14,
          '1110011': 15, '1110100': 16, '1110101': 17, '1110110': 18, '1110111': 19, '1111000': 20,
          '1111001': 21, '111111': 22, '111101': None}
B_8X8 = 22
# MvCnt of a skipped or direct B macroblock: two lists in each 8x8 quadrant.
DIRECT_VECTORS = 8
REF_IDX = 54
MVD, QP_DELTA, CHROMA_MODE, PREVIOUS_MODE, REMAINING_MODE = (40, 47), 60, 64, 68, 69
CBP_LUMA, CBP_CHROMA, CODED_BLOCK, SIGNIFICANT, LAST, LEVEL = 73, 77, 85, 105, 166, 227
TRANSFORM_SIZE, SIGNIFICANT_8X8, LAST_8X8, LEVEL_8X8 = 399, 402, 417, 426
# ctxBlockCat: Intra16x16DCLevel, Intra16x16ACLevel, LumaLevel4x4, ChromaDCLevel, ChromaACLevel.
LUMA_DC, LUMA_AC, LUMA, CHROMA_DC, CHROMA_AC = range(5)
MAX_COEFFICIENTS = (16, 15, 16, 4, 15)


def _literal(text, name):
    found = re.findall(r'^pub const ' + name + r': [^=]+= (.*?);$', text, re.M | re.S)
    if len(found) != 1:
        raise ValueError(f'missing or ambiguous specification table {name}')
    return found[0]


def spec_tables(path=TABLES):
    """The tables of clause 9 this reader uses, from the generated file."""
    text = path.read_text()
    if len(text) > 1 << 20:
        raise ValueError('oversized specification table owner')

    def numbers(name, count):
        values = [int(v) for v in re.findall(r'-?\d+', _literal(text, name))]
        if len(values) != count:
            raise ValueError(f'wrong size of specification table {name}')
        return values

    pairs = [(int(m), int(n)) for m, n in re.findall(r'\((-?\d+), (-?\d+)\)', _literal(text, 'CABAC_INIT_MN'))]
    if len(pairs) != 4 * 1024:
        raise ValueError('wrong size of specification table CABAC_INIT_MN')
    tables = {
        'init': [pairs[i * 1024:(i + 1) * 1024] for i in range(4)],
        'range': numbers('RANGE_TAB_LPS_BY_STATE', 512),
        'next': numbers('NEXT_STATE', 256),
    }
    for key, name in (('coded', 'BLOCK_CAT_OFFSET_CODED_BLOCK_FLAG'),
                      ('significant', 'BLOCK_CAT_OFFSET_SIGNIFICANT_COEFF_FLAG'),
                      ('last', 'BLOCK_CAT_OFFSET_LAST_SIGNIFICANT_COEFF_FLAG'),
                      ('level', 'BLOCK_CAT_OFFSET_COEFF_ABS_LEVEL_MINUS1')):
        tables[key] = numbers(name, 14)
    for key, name in (('significant8', 'SIG_CTX_INC_8X8_FRAME'), ('last8', 'LAST_CTX_INC_8X8')):
        tables[key] = numbers(name, 64)
    for name, rows, fields, sizes in (('COEFF_TOKEN', 6, 4, [62] * 4 + [14, 30]),
                                      ('TOTAL_ZEROS_4X4', 15, 3, [16 - i for i in range(15)]),
                                      ('TOTAL_ZEROS_CHROMA_DC_2X2', 3, 3, [4 - i for i in range(3)]),
                                      ('RUN_BEFORE', 7, 3, [2, 3, 4, 5, 6, 7, 15])):
        literal = _literal(text, name)
        row_text = re.findall(r'&\[(.*?)\]', literal, re.S)
        if len(row_text) != rows or re.sub(r'&\[.*?\]', '', literal, flags=re.S).strip('[], \n'):
            raise ValueError(f'wrong rows of specification table {name}')
        entry = r'\((\d+), 0b([01]+)' + r', (\d+)' * (fields - 2) + r'\)'
        lists = []
        for row, size in zip(row_text, sizes):
            if re.sub(entry, '', row).strip(', \n'):
                raise ValueError(f'malformed row of specification table {name}')
            codes = [(int(length), code, *map(int, rest)) for length, code, *rest in re.findall(entry, row)]
            words = sorted(code for _, code, *_ in codes)
            if (len(codes) != size or any(len(code) != length or not 1 <= length <= 16 for length, code, *_ in codes)
                    or len({tuple(rest) for _, _, *rest in codes}) != size
                    or any(b.startswith(a) for a, b in zip(words, words[1:]))):
                raise ValueError(f'invalid codewords in specification table {name}')
            lists.append([(length, int(code, 2), *rest) for length, code, *rest in codes])
        tables[name] = lists
    return tables


def vlc_tables(tables):
    """The CAVLC code tables in the packed form `code << 5 | length` the
    CAVLC reader takes: coeff_token by TotalCoeff * 4 + TrailingOnes and
    nC class, total_zeros by tzVlcIndex and run_before by zerosLeft."""
    tokens = [[0] * 5 for _ in range(68)]
    for column, codes in enumerate(tables['COEFF_TOKEN'][:5]):
        for length, code, trailing, total in codes:
            tokens[total * 4 + trailing][column] = code << 5 | length

    def packed(lists):
        rows = []
        for codes in lists:
            row = [0] * 16
            for length, code, value in codes:
                row[value] = code << 5 | length
            rows.append(tuple(row))
        return tuple(rows)

    return {'TOKENS': tuple(tuple(r) for r in tokens), 'ZEROS': packed(tables['TOTAL_ZEROS_4X4']),
            'CHROMA_ZEROS': packed(tables['TOTAL_ZEROS_CHROMA_DC_2X2']), 'RUNS': packed(tables['RUN_BEFORE'])}


class Engine:
    """The arithmetic decoding engine of clause 9.3.3.2 over byte-aligned
    slice data, counting the bits it reads (clause A.3.1) and the bins it
    decodes (clause 7.4.2.10)."""

    def __init__(self, data, tables, qp, slot):
        self.data = data
        self.at = 0
        self.tables = tables
        self.reads = 0
        self.bins = 0
        qp = min(max(qp, 0), 51)
        self.contexts = []
        for m, n in tables['init'][slot][:CONTEXTS]:
            pre = min(max(((m * qp) >> 4) + n, 1), 126)
            self.contexts.append((63 - pre) << 1 if pre <= 63 else (pre - 64) << 1 | 1)
        self.range = 510
        self.offset = 0
        for _ in range(9):
            self.offset = self.offset << 1 | self._bit()
        self.reads = 0
        if self.offset >= 510:
            raise ValueError('codIOffset at the start of slice data')

    def _bit(self):
        if self.at >= len(self.data) * 8:
            raise ValueError('CABAC slice data read past its end')
        bit = self.data[self.at // 8] >> (7 - self.at % 8) & 1
        self.at += 1
        self.reads += 1
        return bit

    def _renormalize(self):
        while self.range < 256:
            self.range <<= 1
            self.offset = self.offset << 1 | self._bit()

    def decision(self, context):
        state = self.contexts[context]
        lps = self.tables['range'][state << 2 | (self.range >> 6 & 3)]
        self.range -= lps
        self.bins += 1
        if self.offset >= self.range:
            self.offset -= self.range
            self.range = lps
            self.contexts[context] = self.tables['next'][128 + state]
            bin_value = 1 - (state & 1)
        else:
            self.contexts[context] = self.tables['next'][state]
            bin_value = state & 1
        self._renormalize()
        return bin_value

    def bypass(self):
        self.bins += 1
        self.offset = self.offset << 1 | self._bit()
        if self.offset >= self.range:
            self.offset -= self.range
            return 1
        return 0

    def terminate(self):
        self.bins += 1
        self.range -= 2
        if self.offset >= self.range:
            return 1
        self._renormalize()
        return 0

    def exp_golomb(self, k):
        value = 0
        while self.bypass():
            value += 1 << k
            k += 1
            if k > 31:
                raise ValueError('overlong Exp-Golomb suffix')
        while k:
            k -= 1
            value += self.bypass() << k
        return value

    def finish(self):
        """After end_of_slice_flag: the last bit read is rbsp_stop_one_bit
        and only alignment zero bits follow."""
        stop = self.at - 1
        if self.data[stop // 8] >> (7 - stop % 8) & 1 != 1:
            raise ValueError('missing rbsp_stop_one_bit after end_of_slice_flag')
        if self.data[stop // 8] & ((1 << (7 - stop % 8)) - 1) or stop // 8 + 1 != len(self.data):
            raise ValueError('slice data after the rbsp trailing bits')


class Mb:
    def __init__(self, skip=False, intra=False, intra4=False, cbp=0, chroma_mode=0, direct=False):
        self.skip, self.intra, self.intra4, self.cbp, self.chroma_mode = skip, intra, intra4, cbp, chroma_mode
        self.direct = direct
        self.eight = False
        self.coded = set()
        self.mvd = [[[0, 0] for _ in range(16)] for _ in range(2)]
        # The 8x8 blocks that predict from list 0 with a reference index above 0.
        self.above_zero = set()


def _luma_neighbours(mb, left, top, block):
    """The 4x4 luma blocks left of and above raster block `block`, as
    (macroblock or None, block): clause 6.4.11.4."""
    x, y = block % 4, block // 4
    return ((mb, block - 1) if x else (left, block + 3)), ((mb, block - 4) if y else (top, block + 12))


def _chroma_neighbours(mb, left, top, block):
    x, y = block % 2, block // 2
    return ((mb, block - 1) if x else (left, block + 1)), ((mb, block - 2) if y else (top, block + 2))


def _flag(mb, key, intra):
    """condTermFlagN of coded_block_flag (clause 9.3.3.1.1.9) for a block
    `key` of macroblock `mb`, None when mbAddrN is not available."""
    if mb is None:
        return int(intra)
    return int(key in mb.coded)


class Slice:
    def __init__(self, data, tables, qp, p_slice, mbw, mbh, b_slice=False, active=1, eight=False):
        self.engine = Engine(data, tables, qp, 1 if p_slice or b_slice else 0)
        # The active entries of a P slice's list 0, and each ref_idx_l0 read.
        self.active = active
        self.references = []
        # transform_8x8_mode_flag, and each transform_size_8x8_flag read of an
        # inter macroblock.
        self.eight = eight
        self.sizes = []
        self.tables = tables
        self.p_slice = p_slice and not b_slice
        self.b_slice = b_slice
        self.mbw, self.mbh = mbw, mbh
        self.mbs = []

    def neighbours(self, address):
        x, y = address % self.mbw, address // self.mbw
        return (self.mbs[address - 1] if x else None), (self.mbs[address - self.mbw] if y else None)

    def macroblocks(self, admit):
        """Parses slice_data(); `admit(count, mode, bits, subtypes)` receives each macroblock."""
        e = self.engine
        total = self.mbw * self.mbh
        for address in range(total):
            left, top = self.neighbours(address)
            if self.p_slice or self.b_slice:
                inc = sum(int(n is not None and not n.skip) for n in (left, top))
                if e.decision((SKIP_B if self.b_slice else SKIP) + inc):
                    self.mbs.append(Mb(skip=True, direct=self.b_slice))
                    if self.b_slice:
                        admit(DIRECT_VECTORS, 'B_Skip', 0, ())
                    else:
                        admit(1, 'P_Skip', 0, ())
                    if e.terminate() != (address + 1 == total):
                        raise ValueError('end_of_slice_flag before the last macroblock or missing')
                    continue
            start = e.reads
            mb, mode, count, subtypes = self.macroblock(left, top)
            self.mbs.append(mb)
            admit(count, mode, e.reads - start, subtypes)
            if e.terminate() != (address + 1 == total):
                raise ValueError('end_of_slice_flag before the last macroblock or missing')
        e.finish()

    def intra_type(self, left, top):
        e = self.engine
        if self.p_slice or self.b_slice:
            base = MB_TYPE_B_INTRA if self.b_slice else MB_TYPE_P_INTRA
            first = base
            pattern, chroma, chroma2, high, low = base + 1, base + 2, base + 2, base + 3, base + 3
        else:
            base = MB_TYPE_I
            first = base + sum(int(n is not None and not n.intra4) for n in (left, top))
            pattern, chroma, chroma2, high, low = base + 3, base + 4, base + 5, base + 6, base + 7
        if not e.decision(first):
            return None, 0, 0
        if e.terminate():
            raise ValueError('I_PCM is outside the encoder syntax')
        cbpy = 15 * e.decision(pattern)
        cbpc = 0
        if e.decision(chroma):
            cbpc = 2 if e.decision(chroma2) else 1
        mode = e.decision(high) << 1 | e.decision(low)
        return mode, cbpy, cbpc

    def macroblock(self, left, top):
        e = self.engine
        if self.b_slice:
            inc = sum(int(n is not None and not n.skip and not n.direct) for n in (left, top))
            bins = ''
            while bins not in B_BINS:
                at = len(bins)
                context = inc if at == 0 else 3 if at == 1 else 4 if at == 2 and bins[1] == '1' else 5
                bins += str(e.decision(MB_TYPE_B + context))
            mbtype = B_BINS[bins]
            if mbtype == B_8X8:
                raise ValueError('B mb_type outside the encoder syntax')
            if mbtype is not None:
                return self.b_inter(left, top, mbtype)
        inter = False
        if self.p_slice:
            if not e.decision(MB_TYPE_P):
                inter = True
                b1 = e.decision(MB_TYPE_P + 1)
                b2 = e.decision(MB_TYPE_P + (3 if b1 else 2))
                kind = {(0, 0): 0, (1, 1): 1, (1, 0): 2, (0, 1): 3}[(b1, b2)]
        mb = Mb(intra=not inter)
        subtypes = ()
        count = 0
        intra16 = False
        if inter:
            mode = P_TYPES[kind]
            parts = list(P_PARTS[kind])
            if kind == 3:
                subtypes = []
                for _ in range(4):
                    if e.decision(SUB_MB_TYPE_P):
                        subtypes.append(0)
                    elif not e.decision(SUB_MB_TYPE_P + 1):
                        subtypes.append(1)
                    else:
                        subtypes.append(2 if e.decision(SUB_MB_TYPE_P + 2) else 3)
                parts = [(x + sx, y + sy, w, h) for (x, y, _, _), s in zip(P_PARTS[3], subtypes)
                         for sx, sy, w, h in SUB_PARTS[s]]
            count = len(parts)
            if self.active > 1:
                for x, y, w, h in P_PARTS[kind]:
                    self.reference(mb, left, top, x, y, w, h)
            for x, y, w, h in parts:
                block = y * 4 + x
                for component in (0, 1):
                    (na, ba), (nb, bb) = _luma_neighbours(mb, left, top, block)
                    self.vector(mb, 0, component, (na, ba), (nb, bb), x, y, w, h)
            cbpy, cbpc = self.pattern(mb, left, top)
            if cbpy and not any(subtypes):
                self.transform_size(mb, left, top)
        else:
            i16_mode, cbpy, cbpc = self.intra_type(left, top)
            intra16 = i16_mode is not None
            mb.intra4 = not intra16
            mode = 'I_16x16' if intra16 else 'I_4x4'
            if not intra16:
                if self.eight and self.engine.decision(TRANSFORM_SIZE + self.size_context(left, top)):
                    raise ValueError('Intra 8x8 is outside the encoder syntax')
                for _ in range(16):
                    if not e.decision(PREVIOUS_MODE):
                        for _ in range(3):
                            e.decision(REMAINING_MODE)
            inc = sum(int(n is not None and n.intra and n.chroma_mode != 0) for n in (left, top))
            chroma_mode = 0
            while chroma_mode < 3 and e.decision(CHROMA_MODE + (inc if chroma_mode == 0 else 3)):
                chroma_mode += 1
            mb.chroma_mode = chroma_mode
            if not intra16:
                cbpy, cbpc = self.pattern(mb, left, top)
        self.coded(mb, intra16, cbpy, cbpc, left, top)
        return mb, mode, count, tuple(subtypes)

    def coded(self, mb, intra16, cbpy, cbpc, left, top):
        mb.cbp = cbpy | cbpc << 4
        if intra16 or mb.cbp:
            if self.engine.decision(QP_DELTA):
                raise ValueError('mb_qp_delta is not zero at a fixed QP')
        self.residual(mb, left, top, intra16, cbpy, cbpc)

    def b_inter(self, left, top, mbtype):
        """The rest of a macroblock of B mb_type `mbtype` from 0
        (B_Direct_16x16) to 21."""
        mb = Mb(direct=mbtype == 0)
        if mbtype == 0:
            mode, count = 'B_Direct_16x16', DIRECT_VECTORS
        else:
            mode, shape, lists = B_TYPES[mbtype - 1]
            count = sum(len(used) for used in lists)
            for chosen in (0, 1):
                for (x, y, w, h), used in zip(P_PARTS[shape], lists):
                    if chosen in used:
                        (na, ba), (nb, bb) = _luma_neighbours(mb, left, top, y * 4 + x)
                        for component in (0, 1):
                            self.vector(mb, chosen, component, (na, ba), (nb, bb), x, y, w, h)
        cbpy, cbpc = self.pattern(mb, left, top)
        if cbpy:
            self.transform_size(mb, left, top)
        self.coded(mb, False, cbpy, cbpc, left, top)
        return mb, mode, count, ()

    @staticmethod
    def size_context(left, top):
        return sum(int(n is not None and n.eight) for n in (left, top))

    def transform_size(self, mb, left, top):
        """transform_size_8x8_flag of an inter macroblock whose partitions are
        all at least 8x8, when the picture parameter set allows it."""
        if self.eight:
            mb.eight = bool(self.engine.decision(TRANSFORM_SIZE + self.size_context(left, top)))
            self.sizes.append(mb.eight)

    def reference(self, mb, left, top, x, y, w, h):
        """ref_idx_l0 of the macroblock partition at 4x4 block (`x`, `y`),
        `w` by `h` blocks: unary bins whose first context reads whether the
        8x8 blocks left of and above it use a reference index above 0
        (clause 9.3.3.1.1.6)."""
        (na, ba), (nb, bb) = _luma_neighbours(mb, left, top, y * 4 + x)
        above = [int(n is not None and (k // 8 * 2 + k % 4 // 2) in n.above_zero) for n, k in ((na, ba), (nb, bb))]
        value = 0
        while self.engine.decision(REF_IDX + (above[0] + 2 * above[1] if value == 0 else 4 if value == 1 else 5)):
            value += 1
            if value >= self.active:
                raise ValueError('ref_idx_l0 past the reference picture list')
        self.references.append(value)
        if value:
            for b8 in range(4):
                if x <= b8 % 2 * 2 < x + w and y <= b8 // 2 * 2 < y + h:
                    mb.above_zero.add(b8)

    def vector(self, mb, chosen, component, a, b, x, y, w, h):
        """One mvd_lX component of the partition at 4x4 block (`x`, `y`), `w`
        by `h` blocks, whose neighbouring blocks are `a` and `b`."""
        total = sum(n.mvd[chosen][k][component] if n is not None else 0 for n, k in (a, b))
        value = self.mvd(MVD[component], 0 if total < 3 else 1 if total <= 32 else 2)
        if not -32768 <= value <= 32767:
            raise ValueError(f'mvd_l{chosen} outside its range')
        for cy in range(y, y + h):
            for cx in range(x, x + w):
                mb.mvd[chosen][cy * 4 + cx][component] = abs(value)

    def mvd(self, base, inc):
        e = self.engine
        if not e.decision(base + inc):
            return 0
        value = 1
        while value < 9 and e.decision(base + 3 + min(value - 1, 3)):
            value += 1
        if value == 9:
            value += e.exp_golomb(3)
        return -value if e.bypass() else value

    def pattern(self, mb, left, top):
        e = self.engine
        cbpy = 0
        for b8 in range(4):
            if b8 % 2:
                a = int(not cbpy >> (b8 - 1) & 1)
            else:
                a = int(left is not None and not left.cbp >> (b8 + 1) & 1)
            if b8 >= 2:
                b = int(not cbpy >> (b8 - 2) & 1)
            else:
                b = int(top is not None and not top.cbp >> (b8 + 2) & 1)
            cbpy |= e.decision(CBP_LUMA + a + 2 * b) << b8

        def term(n, bin_index):
            return int(n is not None and not n.skip and (n.cbp >> 4) > bin_index)

        cbpc = 0
        for bin_index in range(2):
            inc = term(left, bin_index) + 2 * term(top, bin_index) + 4 * bin_index
            if not e.decision(CBP_CHROMA + inc):
                break
            cbpc += 1
        return cbpy, cbpc

    def residual(self, mb, left, top, intra16, cbpy, cbpc):
        if intra16:
            inc = _flag(left, 'dc', True) + 2 * _flag(top, 'dc', True)
            if self.block(LUMA_DC, inc):
                mb.coded.add('dc')
        for blk in range(16):
            if not cbpy >> (blk // 4) & 1:
                continue
            x = blk // 4 % 2 * 2 + blk % 2
            y = blk // 8 * 2 + blk // 2 % 2
            block = y * 4 + x
            if mb.eight:
                if blk % 4 == 0:
                    self.block_8x8()
                mb.coded.add(('y', block))
                continue
            (na, ba), (nb, bb) = _luma_neighbours(mb, left, top, block)
            inc = _flag(na, ('y', ba), mb.intra) + 2 * _flag(nb, ('y', bb), mb.intra)
            if self.block(LUMA_AC if intra16 else LUMA, inc):
                mb.coded.add(('y', block))
        if cbpc:
            for c in range(2):
                inc = _flag(left, ('dc', c), mb.intra) + 2 * _flag(top, ('dc', c), mb.intra)
                if self.block(CHROMA_DC, inc):
                    mb.coded.add(('dc', c))
        if cbpc == 2:
            for c in range(2):
                for block in range(4):
                    (na, ba), (nb, bb) = _chroma_neighbours(mb, left, top, block)
                    inc = _flag(na, (c, ba), mb.intra) + 2 * _flag(nb, (c, bb), mb.intra)
                    if self.block(CHROMA_AC, inc):
                        mb.coded.add((c, block))

    def block(self, category, inc):
        """residual_block_cabac (clause 7.3.5.3.3); returns coded_block_flag."""
        e, t = self.engine, self.tables
        if not e.decision(CODED_BLOCK + t['coded'][category] + inc):
            return 0
        count = MAX_COEFFICIENTS[category]
        significant = 0
        for i in range(count - 1):
            inc = min(i, 2) if category == CHROMA_DC else i
            if e.decision(SIGNIFICANT + t['significant'][category] + inc):
                significant += 1
                if e.decision(LAST + t['last'][category] + inc):
                    break
        else:
            significant += 1
        self.levels(LEVEL + t['level'][category], significant, 4 - (category == CHROMA_DC))
        return 1

    def block_8x8(self):
        """residual_block_cabac of an 8x8 luma block, which has no
        coded_block_flag in 4:2:0."""
        e, t = self.engine, self.tables
        significant = 0
        for i in range(63):
            if e.decision(SIGNIFICANT_8X8 + t['significant8'][i]):
                significant += 1
                if e.decision(LAST_8X8 + t['last8'][i]):
                    break
        else:
            significant += 1
        self.levels(LEVEL_8X8, significant, 4)

    def levels(self, base, significant, limit):
        """coeff_abs_level_minus1 and coeff_sign_flag of `significant` levels."""
        e = self.engine
        ones = greater = 0
        for _ in range(significant):
            value = 0
            if e.decision(base + (0 if greater else min(4, 1 + ones))):
                value = 1
                context = base + 5 + min(limit, greater)
                while value < 14 and e.decision(context):
                    value += 1
                if value == 14:
                    value += e.exp_golomb(0)
                greater += 1
            else:
                ones += 1
            e.bypass()
            if value >= 1 << 16:
                raise ValueError('coefficient level outside the encoder range')


def strip_zero_words(nal):
    """The NAL unit without its trailing cabac_zero_word (0x000003), and
    their count."""
    words = 0
    while nal.endswith(b'\0\0\3'):
        nal = nal[:-3]
        words += 1
    return nal, words


def bin_bound(bins, nal_bytes, macroblocks):
    """Clause 7.4.2.10 for one slice per picture."""
    return 3 * bins <= 32 * nal_bytes + 3 * RAW_MB_BITS * macroblocks // 32
