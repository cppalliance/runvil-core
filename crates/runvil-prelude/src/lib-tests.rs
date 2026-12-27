use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;

use runvil_types::PackId;

use super::{
    LuaIter, LuaKind, LuaMark, LuaStatus, LuaValue, NativeCallback, PreludeFrame, PreludeOps,
    UserdataSpec, native_prelude, open_native_prelude,
};

struct StubOps {
    cx_bits: u64,
    error: String,
    strings: Vec<Vec<u8>>,
    fields: HashMap<(u64, String), LuaValue>,
}

impl StubOps {
    fn new(cx_bits: u64) -> Self {
        Self {
            cx_bits,
            error: String::new(),
            strings: Vec::new(),
            fields: HashMap::new(),
        }
    }
}

impl PreludeOps for StubOps {
    fn cx_bits(&self) -> u64 {
        self.cx_bits
    }

    fn misuse(&mut self, message: &str) -> LuaStatus {
        message.clone_into(&mut self.error);
        LuaStatus::ErrMisuse
    }

    fn raise(&mut self, message: &str) -> LuaStatus {
        message.clone_into(&mut self.error);
        LuaStatus::ErrLua
    }

    fn error_message(&mut self) -> Result<&str, LuaStatus> {
        Ok(&self.error)
    }

    fn clear_error(&mut self) -> LuaStatus {
        self.error.clear();
        LuaStatus::Ok
    }

    fn check_cancel(&mut self) -> LuaStatus {
        LuaStatus::Ok
    }

    fn mark(&mut self) -> Result<LuaMark, LuaStatus> {
        Ok(LuaMark(self.strings.len() as u64))
    }

    fn release_to(&mut self, mark: LuaMark) -> LuaStatus {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "test arena size fits in usize"
        )]
        self.strings.truncate(mark.0 as usize);
        LuaStatus::Ok
    }

    fn new_string(&mut self, bytes: &[u8]) -> Result<LuaValue, LuaStatus> {
        let idx = self.strings.len() as u64;
        self.strings.push(bytes.to_vec());
        Ok(LuaValue {
            kind: LuaKind::String.raw(),
            reserved: 0,
            payload: idx,
        })
    }

    fn string_bytes(&mut self, value: LuaValue) -> Result<&[u8], LuaStatus> {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "test arena index fits in usize"
        )]
        let slot = self
            .strings
            .get(value.payload as usize)
            .ok_or(LuaStatus::ErrMisuse)?;
        Ok(slot)
    }

    fn new_table(&mut self, _: u32, _: u32, _: u32) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue {
            kind: LuaKind::Table.raw(),
            reserved: 0,
            payload: 1,
        })
    }

    fn mark_list(&mut self, _: LuaValue) -> LuaStatus {
        LuaStatus::Ok
    }

    fn is_list(&mut self, _: LuaValue) -> Result<bool, LuaStatus> {
        Ok(false)
    }

    fn get(&mut self, _: LuaValue, _: LuaValue) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue::nil())
    }

    fn get_field(&mut self, object: LuaValue, name: &str) -> Result<LuaValue, LuaStatus> {
        Ok(self
            .fields
            .get(&(object.payload, name.to_owned()))
            .copied()
            .unwrap_or_else(LuaValue::nil))
    }

    fn raw_get(&mut self, _: LuaValue, _: LuaValue) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue::nil())
    }

    fn set(&mut self, _: LuaValue, _: LuaValue, _: LuaValue) -> LuaStatus {
        LuaStatus::Ok
    }

    fn set_field(&mut self, object: LuaValue, name: &str, value: LuaValue) -> LuaStatus {
        self.fields.insert((object.payload, name.to_owned()), value);
        LuaStatus::Ok
    }

    fn raw_len(&mut self, _: LuaValue) -> Result<i64, LuaStatus> {
        Ok(0)
    }

    fn set_metatable(&mut self, _: LuaValue, _: LuaValue) -> LuaStatus {
        LuaStatus::Ok
    }

    fn raw_equal(&mut self, a: LuaValue, b: LuaValue) -> Result<bool, LuaStatus> {
        Ok(a == b)
    }

    fn iter_begin(&mut self, _: LuaValue) -> Result<LuaIter, LuaStatus> {
        Ok(LuaIter(1))
    }

    fn iter_next(&mut self, _: LuaIter) -> Result<Option<(LuaValue, LuaValue)>, LuaStatus> {
        Ok(None)
    }

    fn new_function(
        &mut self,
        _: &str,
        _: NativeCallback,
        _: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue {
            kind: LuaKind::Function.raw(),
            reserved: 0,
            payload: 1,
        })
    }

    fn call(
        &mut self,
        _: LuaValue,
        _: &[LuaValue],
        nresults: usize,
    ) -> Result<Vec<LuaValue>, LuaStatus> {
        Ok(vec![LuaValue::nil(); nresults])
    }

    fn return_values(&mut self, _: &[LuaValue]) -> LuaStatus {
        LuaStatus::Ok
    }

    fn new_userdata(
        &mut self,
        _: Arc<UserdataSpec>,
        _: *mut c_void,
        _: Arc<dyn Send + Sync>,
    ) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue {
            kind: LuaKind::UserData.raw(),
            reserved: 0,
            payload: 1,
        })
    }

    fn userdata_data(&mut self, _: LuaValue, _: usize) -> Result<*mut c_void, LuaStatus> {
        Ok(ptr::null_mut())
    }

    fn get_user_value(
        &mut self,
        _: LuaValue,
        _: usize,
        _: u32,
        _: u32,
    ) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue::nil())
    }

    fn set_user_value(&mut self, _: LuaValue, _: usize, _: u32, _: u32, _: LuaValue) -> LuaStatus {
        LuaStatus::Ok
    }

    fn from_json(&mut self, _: &str, _: &str) -> Result<LuaValue, LuaStatus> {
        Ok(LuaValue::null())
    }

    fn to_json(&mut self, _: &str, _: LuaValue) -> Result<LuaValue, LuaStatus> {
        self.new_string(b"null")
    }
}

#[test]
fn status_kind_and_scalar_constructors_round_trip() {
    for (raw, expected) in [
        (0, LuaStatus::Ok),
        (1, LuaStatus::ErrLua),
        (2, LuaStatus::ErrFatal),
        (3, LuaStatus::ErrType),
        (4, LuaStatus::ErrMisuse),
    ] {
        assert_eq!(LuaStatus::from_raw(raw), expected);
        assert_eq!(expected.raw(), raw);
    }
    assert_eq!(LuaStatus::from_raw(99), LuaStatus::ErrMisuse);

    for raw in 0..=10 {
        let kind = LuaKind::from_raw(raw).unwrap();
        assert_eq!(kind.raw(), raw);
        assert_eq!(kind.is_handle(), raw >= 6);
    }
    assert_eq!(LuaKind::from_raw(11), None);

    assert_eq!(
        LuaValue::nil(),
        LuaValue {
            kind: 0,
            reserved: 0,
            payload: 0
        }
    );
    assert_eq!(
        LuaValue::null(),
        LuaValue {
            kind: 4,
            reserved: 0,
            payload: 0
        }
    );
    assert_eq!(LuaValue::boolean(true).payload, 1);
    assert_eq!(LuaValue::integer(-7).payload, (-7_i64).cast_unsigned());
    assert_eq!(LuaValue::number(2.5).payload, 2.5_f64.to_bits());
}

#[test]
fn native_prelude_runs_against_a_vm_free_frame() {
    let opener = native_prelude(|frame, env, pack_id| {
        let s = frame
            .new_string(pack_id.as_str().as_bytes())
            .map_err(|_| "string".to_owned())?;
        if frame.set_field(env, "pack", s) != LuaStatus::Ok {
            return Err("set_field".to_owned());
        }
        Ok(())
    });

    let mut ops = StubOps::new(77);
    let env = LuaValue {
        kind: LuaKind::Table.raw(),
        reserved: 0,
        payload: 9,
    };
    let pack = PackId::parse("demo").unwrap();
    {
        let mut frame = PreludeFrame::new(&mut ops);
        assert_eq!(frame.cx_bits(), 77);
        open_native_prelude(&opener, &mut frame, env, &pack).unwrap();
        let stored = frame.get_field(env, "pack").unwrap();
        assert_eq!(frame.string_bytes(stored).unwrap(), b"demo");
    }
}
