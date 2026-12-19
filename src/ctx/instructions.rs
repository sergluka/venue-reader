use super::{native, Ctx};
use crate::codec::{LineTokens, SkipReason};

pub fn scan(bytes: &[u8], ctx: &Ctx) -> Result<LineTokens, SkipReason> {
    native::scan(bytes, ctx).map(|scan| scan.tokens)
}
