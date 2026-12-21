use linqr::entity::{ColType, ColumnType, DecodeError, ScalarDomain};
use linqr::ir::Scalar;
use linqr::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq)]
struct OpaqueId(i64);

impl ColumnType for OpaqueId {
    const COL: ColType = ColType::I64;
    const DOMAIN: ScalarDomain = ScalarDomain::Signed {
        min: i64::MIN,
        max: i64::MAX,
    };
    fn to_scalar(&self) -> Scalar { Scalar::I64(self.0) }
    fn dup(&self) -> Self { *self }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        i64::try_from_scalar(s).map(OpaqueId)
    }
    fn from_scalar(s: Scalar) -> Self { OpaqueId(i64::from_scalar(s)) }
}

#[derive(Projection)]
struct Record {
    tag: OpaqueId,
}

fn main() {
    let _ = Record::plan().query(q!(|r| r.tag >= OpaqueId(1)));
}
