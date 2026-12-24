use super::{Context, Phase, RANGE_TAB_LPS, TRANS_IDX_LPS, TRANS_IDX_MPS};
use crate::{Error, Result, bits::Bits};

pub(crate) struct Cabac<'a, 'b> {
    input: Bits<'a>,
    range: u16,
    offset: u16,
    last_bit: bool,
    phase: Phase,
    remaining_bin_budget: &'b mut u64,
}

impl<'a, 'b> Cabac<'a, 'b> {
    pub(crate) fn snapshot(&self) -> (usize, u16, u16, bool, u8, u64) {
        (
            self.position(),
            self.range,
            self.offset,
            self.last_bit,
            self.phase as u8,
            *self.remaining_bin_budget,
        )
    }

    pub(crate) fn new(bytes: &'a [u8], remaining_bin_budget: &'b mut u64) -> Result<Self> {
        let mut decoder = Self {
            input: Bits::new(bytes),
            range: 510,
            offset: 0,
            last_bit: false,
            phase: Phase::Active,
            remaining_bin_budget,
        };
        decoder.initialize()?;
        Ok(decoder)
    }

    pub(crate) fn position(&self) -> usize {
        self.input.position()
    }

    #[cfg(test)]
    pub(crate) fn raw_bits(&mut self, width: u32) -> Result<u32> {
        if self.phase != Phase::Terminated || width > 32 {
            self.phase = Phase::Failed;
            return Err(Error::InvalidData("cabac_raw_state"));
        }
        let result = self.input.u(width);
        if result.is_err() {
            self.phase = Phase::Failed;
        }
        result
    }

    #[cfg(test)]
    pub(crate) fn restart(&mut self) -> Result<()> {
        if self.phase != Phase::Terminated || self.position() % 8 != 0 {
            self.phase = Phase::Failed;
            return Err(Error::InvalidData("cabac_restart_state"));
        }
        self.range = 510;
        self.offset = 0;
        self.last_bit = false;
        let result = self.initialize();
        self.phase = if result.is_ok() {
            Phase::Active
        } else {
            Phase::Failed
        };
        result
    }

    fn initialize(&mut self) -> Result<()> {
        for _ in 0..9 {
            self.offset = (self.offset << 1) | self.read_bit()?;
        }
        if self.offset >= 510 {
            return Err(Error::InvalidData("cabac_initial_offset"));
        }
        Ok(())
    }

    pub(crate) fn decision(&mut self, context: &mut Context) -> Result<bool> {
        self.start_bin()?;
        let result = self.decode_decision(context);
        self.record(result)
    }

    pub(crate) fn bypass(&mut self) -> Result<bool> {
        self.start_bin()?;
        let result = self.decode_bypass();
        self.record(result)
    }

    #[cfg(test)]
    pub(crate) fn terminate(&mut self) -> Result<bool> {
        self.start_bin()?;
        let result = self.decode_terminate();
        self.record(result)
    }

    fn start_bin(&mut self) -> Result<()> {
        if self.phase != Phase::Active {
            self.phase = Phase::Failed;
            return Err(Error::InvalidData("cabac_ended"));
        }
        let Some(remaining) = self.remaining_bin_budget.checked_sub(1) else {
            self.phase = Phase::Failed;
            return Err(Error::Limit("cabac_bin_budget"));
        };
        *self.remaining_bin_budget = remaining;
        Ok(())
    }

    fn record(&mut self, result: Result<bool>) -> Result<bool> {
        if result.is_err() {
            self.phase = Phase::Failed;
        }
        result
    }

    fn read_bit(&mut self) -> Result<u16> {
        self.last_bit = self
            .input
            .flag()
            .map_err(|_| Error::InvalidData("cabac_truncated"))?;
        Ok(u16::from(self.last_bit))
    }

    fn decode_decision(&mut self, context: &mut Context) -> Result<bool> {
        let (mut state0, mut mps0) = (context.0 >> 1, context.0 & 1 != 0);
        let column = usize::from((self.range >> 6) & 3);
        let lps_range = RANGE_TAB_LPS
            .get(usize::from(state0))
            .and_then(|row| row.get(column))
            .copied()
            .ok_or(Error::InvalidData("cabac_context"))?;
        self.range -= u16::from(lps_range);
        let lps = self.offset >= self.range;
        if lps {
            self.offset -= self.range;
            self.range = u16::from(lps_range);
        }
        let bin = mps0 ^ lps;
        let transitions = if lps { &TRANS_IDX_LPS } else { &TRANS_IDX_MPS };
        let state = transitions
            .get(usize::from(state0))
            .copied()
            .ok_or(Error::InvalidData("cabac_context"))?;
        self.renormalize()?;
        if lps && state0 == 0 {
            mps0 = !mps0;
        }
        state0 = state;
        context.0 = state0 << 1 | u8::from(mps0);
        Ok(bin)
    }

    fn renormalize(&mut self) -> Result<()> {
        while self.range < 256 {
            self.range <<= 1;
            self.offset = (self.offset << 1) | self.read_bit()?;
        }
        if self.offset >= self.range {
            return Err(Error::InvalidData("cabac_offset"));
        }
        Ok(())
    }

    fn decode_bypass(&mut self) -> Result<bool> {
        self.offset = (self.offset << 1) | self.read_bit()?;
        let bin = self.offset >= self.range;
        if bin {
            self.offset -= self.range;
        }
        if self.offset >= self.range {
            return Err(Error::InvalidData("cabac_offset"));
        }
        Ok(bin)
    }

    #[cfg(test)]
    fn decode_terminate(&mut self) -> Result<bool> {
        self.range -= 2;
        if self.offset >= self.range {
            if !self.last_bit {
                return Err(Error::InvalidData("cabac_termination_bit"));
            }
            self.phase = Phase::Terminated;
            return Ok(true);
        }
        self.renormalize()?;
        Ok(false)
    }
}
