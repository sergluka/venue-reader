//! Selects the framing dictionary using only already bounded fields.
use super::{resolve, Ctx, Resolved, Selectors};
use crate::codec::records::{self, DataField, Scan};
use crate::codec::SkipReason;
use crate::dictionary::Datatype;
use crate::tag;

impl Resolved {
    fn record_field(&self, tag: u32, preceding: Option<u32>) -> DataField {
        let transport = self.sources.transport.as_ref();
        let application = self.sources.application.as_ref();
        // An application group can reuse a transport tag with a different wire type.
        if let (Some(transport), Some(application)) = (transport, application) {
            if !transport.ptr_eq(application) {
                let both = [transport, application];
                if let Some(length) = preceding {
                    if let Some(source) = both
                        .into_iter()
                        .find(|source| source.data_length_tag(tag) == Some(length))
                    {
                        return DataField::Data(source.clone());
                    }
                }
                let types = both.map(|source| {
                    source
                        .field_idx(tag)
                        .map(|index| source.field(index).datatype_class())
                });
                match types {
                    [Some(Datatype::Data), Some(other)] if other != Datatype::Data => {
                        return DataField::ScopedScalar(application.clone())
                    }
                    [Some(other), Some(Datatype::Data)] if other != Datatype::Data => {
                        return DataField::ScopedScalar(transport.clone())
                    }
                    _ => {}
                }
            }
        }
        let source = transport
            .filter(|dict| dict.is_header(tag) || dict.is_trailer(tag))
            .or_else(|| application.filter(|dict| dict.field_idx(tag).is_some()))
            .or_else(|| transport.filter(|_| self.resolution.issue.is_none()));
        match source.filter(|dict| dict.is_data(tag)) {
            Some(data) => DataField::Data(data.clone()),
            None => DataField::CheckAfterDecode,
        }
    }
}

pub(super) fn scan(bytes: &[u8], ctx: &Ctx) -> Result<Scan, SkipReason> {
    let mut selectors = Selectors::new(bytes, &[]);
    let mut observed = 0;
    let mut resolved: Option<Resolved> = None;
    records::scan(bytes, ctx.line_bytes, ctx.fields_per_line, |tag, prior| {
        if !ctx.is_data_tag(tag) || tag == tag::BODY_LENGTH {
            return DataField::Scalar;
        }
        let mut changed = false;
        for field in &prior[observed..] {
            changed |= selectors.observe(bytes, field);
        }
        observed = prior.len();
        if changed || resolved.is_none() {
            let (Ok(binding) | Err(binding)) = resolve(ctx, &selectors);
            resolved = Some(binding);
        }
        resolved
            .as_ref()
            .expect("selectors resolved before DATA")
            .record_field(tag, prior.last().map(|field| field.tag))
    })
}

#[cfg(test)]
mod tests;
