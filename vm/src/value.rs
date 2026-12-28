//! Runtime values and JSON marshalling at the host boundary.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;

use serde_json::{json, Map as JMap, Value as J};
use zal_ir::{Program, Ty};

/// FxHash-style hasher: map keys are short trusted-by-construction strings
/// inside one run, so a fast non-cryptographic hash is fine. Iteration order
/// is never observable: `map_keys`, display and JSON sort by key.
#[derive(Default, Clone, Copy)]
pub struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        // Same as zal-rt's FxHasher: whole words, tail from at most two reads.
        const K: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        let mut h = self.0;
        let mut rest = bytes;
        while rest.len() >= 8 {
            let w = u64::from_le_bytes(rest[..8].try_into().unwrap());
            h = (h.rotate_left(5) ^ w).wrapping_mul(K);
            rest = &rest[8..];
        }
        if !rest.is_empty() {
            let n = rest.len();
            let w = if n >= 4 {
                let lo = u32::from_le_bytes(rest[..4].try_into().unwrap()) as u64;
                let hi = u32::from_le_bytes(rest[n - 4..].try_into().unwrap()) as u64;
                lo | (hi << ((n - 4) * 8))
            } else {
                (rest[0] as u64) | ((rest[n / 2] as u64) << 8) | ((rest[n - 1] as u64) << 16)
            };
            h = (h.rotate_left(5) ^ w ^ ((n as u64) << 56)).wrapping_mul(K);
        }
        self.0 = h;
    }
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ i as u64).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    fn finish(&self) -> u64 {
        // Fold high bits into low ones: the multiply step alone leaves the low
        // bits weak, and the table index comes from the low bits.
        let mut h = self.0;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^ (h >> 29)
    }
}

pub type ZMap = HashMap<Rc<str>, Value, BuildHasherDefault<FxHasher>>;

pub fn sorted_entries(m: &ZMap) -> Vec<(&Rc<str>, &Value)> {
    let mut v: Vec<_> = m.iter().collect();
    v.sort_by(|a, b| a.0.cmp(b.0));
    v
}

/// Runtime value. The layout is part of the native ABI (RFC 0002 §3): tag
/// byte at offset 0 in declaration order (Unit=0, Int=1, Bool=2, Str=3,
/// Dur=4, List=5, Map=6, then the runtime-private variants), payload at +8,
/// 24 bytes in total. Never reorder or insert variants before `Map`.
#[derive(Clone, Debug)]
#[repr(C, u8)]
pub enum Value {
    Unit,
    Int(i64),
    Bool(bool),
    Str(Rc<str>),
    Dur(i64),
    List(Rc<Vec<Value>>),
    Map(Rc<ZMap>),
    /// Fixed-size aggregates: one allocation (count header + elements).
    Tuple(Rc<[Value]>),
    Record(Rc<[Value]>),
    Variant(u16, Option<Rc<Value>>),
    Task(u32),
    /// `Secret<T>` (tag 11): the host's JSON for the value, opaque to ZAL code.
    Secret(Rc<SecretBox>),
}

/// Plaintext of a secret value. `Debug` and `Display` print `<redacted>`;
/// the bytes are zeroed when the last reference drops. Only a host adapter
/// reads the plaintext, through [`SecretBox::expose_json`] or
/// [`to_json_host`]; copies made by the JSON layer at that boundary are
/// outside the VM's control.
pub struct SecretBox(Vec<u8>);

impl SecretBox {
    pub fn new(j: &J) -> SecretBox {
        SecretBox(serde_json::to_vec(j).unwrap_or_default())
    }

    /// The plaintext as JSON. For host adapters handing the value to a tool.
    pub fn expose_json(&self) -> J {
        serde_json::from_slice(&self.0).unwrap_or(J::Null)
    }
}

impl std::fmt::Debug for SecretBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for SecretBox {
    fn drop(&mut self) {
        for b in self.0.iter_mut() {
            *b = 0;
        }
        // Keep the zeroing from being optimized away as a dead store.
        std::hint::black_box(&self.0);
    }
}

/// Text that stands in for every secret in output, traces and errors.
pub const REDACTED: &str = "<redacted>";

impl PartialEq for Value {
    fn eq(&self, o: &Value) -> bool {
        use Value::*;
        match (self, o) {
            (Unit, Unit) => true,
            (Int(a), Int(b)) | (Dur(a), Dur(b)) => a == b,
            (Bool(a), Bool(b)) => a == b,
            (Str(a), Str(b)) => a == b,
            (List(a), List(b)) => a == b,
            (Tuple(a), Tuple(b)) | (Record(a), Record(b)) => a == b,
            (Map(a), Map(b)) => a == b,
            (Variant(t1, p1), Variant(t2, p2)) => t1 == t2 && p1 == p2,
            (Task(a), Task(b)) => a == b,
            // Identity only: secrets are never compared by content.
            (Secret(a), Secret(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Unit => write!(f, "()"),
            Value::Int(n) => write!(f, "{n}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Str(s) => write!(f, "{s}"),
            Value::Dur(ms) => write!(f, "{ms}ms"),
            Value::List(_) | Value::Tuple(_) | Value::Record(_) => {
                let xs: &[Value] = match self {
                    Value::List(xs) => xs,
                    Value::Tuple(xs) | Value::Record(xs) => xs,
                    _ => unreachable!(),
                };
                let open = if matches!(self, Value::List(_)) { "[" } else { "(" };
                let close = if matches!(self, Value::List(_)) { "]" } else { ")" };
                write!(f, "{open}")?;
                for (i, x) in xs.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{x}")?;
                }
                write!(f, "{close}")
            }
            Value::Map(m) => {
                write!(f, "{{")?;
                for (i, (k, v)) in sorted_entries(m).into_iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
            Value::Variant(t, None) => write!(f, "#{t}"),
            Value::Variant(t, Some(p)) => write!(f, "#{t}({p})"),
            Value::Task(id) => write!(f, "<task {id}>"),
            Value::Secret(_) => f.write_str(REDACTED),
        }
    }
}

pub fn str_val(s: &str) -> Value {
    Value::Str(Rc::from(s))
}

/// Default value of a type (used by the mock host).
pub fn zero(ty: &Ty, p: &Program) -> Value {
    match ty {
        Ty::Int => Value::Int(0),
        Ty::Bool => Value::Bool(false),
        Ty::Str => str_val(""),
        Ty::Dur => Value::Dur(0),
        Ty::List(_) => Value::List(Rc::new(vec![])),
        Ty::Map(_) => Value::Map(Rc::new(ZMap::default())),
        Ty::Option(_) => Value::Variant(0, None),
        Ty::Result(a, _) => Value::Variant(0, Some(Rc::new(zero(a, p)))),
        Ty::Tuple(ts) => Value::Tuple(ts.iter().map(|t| zero(t, p)).collect()),
        // Crafted IR may name types it does not define: degrade, never panic.
        Ty::Record(n) => match p.record(n) {
            Some(r) => Value::Record(r.fields.iter().map(|(_, t)| zero(t, p)).collect()),
            None => Value::Unit,
        },
        Ty::Enum(n) => match p.enum_def(n).and_then(|e| e.variants.first()) {
            Some(v) => Value::Variant(0, v.1.as_ref().map(|t| Rc::new(zero(t, p)))),
            None => Value::Unit,
        },
        Ty::Secret(t) => Value::Secret(Rc::new(SecretBox::new(&to_json(&zero(t, p), t, p)))),
        _ => Value::Unit,
    }
}

/// JSON of a value by its declared type, with every secret replaced by
/// `"<redacted>"`. Used for output, logs and journals; hosts use
/// [`to_json_host`].
pub fn to_json(v: &Value, ty: &Ty, p: &Program) -> J {
    json_of(v, ty, p, false)
}

/// JSON of an extern argument as the host receives it: secrets in clear.
/// Only host adapters call this, for parameters the program declared
/// `Secret<T>`.
pub fn to_json_host(v: &Value, ty: &Ty, p: &Program) -> J {
    json_of(v, ty, p, true)
}

/// True when a secret occurs anywhere inside `v`.
pub fn has_secret(v: &Value) -> bool {
    let mut todo = vec![v];
    while let Some(x) = todo.pop() {
        match x {
            Value::Secret(_) => return true,
            Value::List(xs) => todo.extend(xs.iter()),
            Value::Tuple(xs) | Value::Record(xs) => todo.extend(xs.iter()),
            Value::Map(m) => todo.extend(m.values()),
            Value::Variant(_, Some(p)) => todo.push(p),
            _ => {}
        }
    }
    false
}

fn json_of(v: &Value, ty: &Ty, p: &Program, reveal: bool) -> J {
    let to_json = |v: &Value, ty: &Ty, p: &Program| json_of(v, ty, p, reveal);
    match (v, ty) {
        (Value::Secret(s), Ty::Secret(_)) if reveal => s.expose_json(),
        (Value::Secret(_), _) => json!(REDACTED),
        (Value::Unit, _) => J::Null,
        (Value::Int(n), _) | (Value::Dur(n), _) => json!(n),
        (Value::Bool(b), _) => json!(b),
        (Value::Str(s), _) => json!(&**s),
        (Value::List(xs), Ty::List(t)) => J::Array(xs.iter().map(|x| to_json(x, t, p)).collect()),
        (Value::Tuple(xs), Ty::Tuple(ts)) => J::Array(xs.iter().zip(ts).map(|(x, t)| to_json(x, t, p)).collect()),
        (Value::Map(m), Ty::Map(t)) => J::Object(sorted_entries(m).into_iter().map(|(k, x)| (k.to_string(), to_json(x, t, p))).collect()),
        (Value::Record(xs), Ty::Record(n)) if p.record(n).is_some() => {
            let r = p.record(n).unwrap();
            J::Object(r.fields.iter().zip(xs.iter()).map(|((f, t), x)| (f.clone(), to_json(x, t, p))).collect())
        }
        (Value::Variant(0, _), Ty::Option(_)) => J::Null,
        (Value::Variant(_, Some(x)), Ty::Option(t)) => to_json(x, t, p),
        (Value::Variant(tag, Some(x)), Ty::Result(a, b)) => {
            if *tag == 0 {
                json!({ "ok": to_json(x, a, p) })
            } else {
                json!({ "err": to_json(x, b, p) })
            }
        }
        (Value::Variant(tag, payload), Ty::Enum(n)) if p.enum_def(n).is_some_and(|e| (*tag as usize) < e.variants.len()) => {
            let (name, pt) = &p.enum_def(n).unwrap().variants[*tag as usize];
            match (payload, pt) {
                (Some(x), Some(t)) => json!({ "variant": name, "value": to_json(x, t, p) }),
                _ => json!(name),
            }
        }
        (v, _) => json!(v.to_string()),
    }
}

pub fn from_json(j: &J, ty: &Ty, p: &Program) -> Result<Value, String> {
    // Never quote JSON that may carry a secret's plaintext.
    let bad = || if ty.contains_secret() { format!("JSON value does not match type {ty}") } else { format!("JSON {} does not match type {}", short(j), ty) };
    Ok(match ty {
        Ty::Unit => Value::Unit,
        Ty::Int => Value::Int(j.as_i64().ok_or_else(bad)?),
        Ty::Dur => Value::Dur(j.as_i64().ok_or_else(bad)?),
        Ty::Bool => Value::Bool(j.as_bool().ok_or_else(bad)?),
        Ty::Str => str_val(j.as_str().ok_or_else(bad)?),
        Ty::List(t) => Value::List(Rc::new(j.as_array().ok_or_else(bad)?.iter().map(|x| from_json(x, t, p)).collect::<Result<_, _>>()?)),
        Ty::Tuple(ts) => {
            let a = j.as_array().filter(|a| a.len() == ts.len()).ok_or_else(bad)?;
            Value::Tuple(a.iter().zip(ts).map(|(x, t)| from_json(x, t, p)).collect::<Result<Vec<_>, _>>()?.into())
        }
        Ty::Map(t) => {
            let o = j.as_object().ok_or_else(bad)?;
            Value::Map(Rc::new(o.iter().map(|(k, x)| Ok((Rc::from(k.as_str()), from_json(x, t, p)?))).collect::<Result<_, String>>()?))
        }
        Ty::Record(n) => {
            let o = j.as_object().ok_or_else(bad)?;
            let r = p.record(n).ok_or_else(bad)?;
            let mut fs = Vec::new();
            for (f, t) in &r.fields {
                let x = o.get(f).ok_or_else(|| format!("missing field `{f}` for {n}"))?;
                fs.push(from_json(x, t, p)?);
            }
            Value::Record(fs.into())
        }
        Ty::Option(t) => {
            if j.is_null() {
                Value::Variant(0, None)
            } else {
                Value::Variant(1, Some(Rc::new(from_json(j, t, p)?)))
            }
        }
        Ty::Result(a, b) => {
            let o: &JMap<String, J> = j.as_object().ok_or_else(bad)?;
            if let Some(x) = o.get("ok") {
                Value::Variant(0, Some(Rc::new(from_json(x, a, p)?)))
            } else if let Some(x) = o.get("err") {
                Value::Variant(1, Some(Rc::new(from_json(x, b, p)?)))
            } else {
                return Err(bad());
            }
        }
        Ty::Secret(t) => {
            // Check the shape now so a malformed secret fails at the boundary;
            // the decoded value is dropped, only the opaque JSON is kept.
            from_json(j, t, p).map_err(|_| format!("secret value does not match type {ty}"))?;
            Value::Secret(Rc::new(SecretBox::new(j)))
        }
        Ty::Enum(n) => {
            let e = p.enum_def(n).ok_or_else(bad)?;
            let (name, payload) = match j {
                J::String(s) => (s.as_str(), None),
                J::Object(o) => (o.get("variant").and_then(|v| v.as_str()).ok_or_else(bad)?, o.get("value")),
                _ => return Err(bad()),
            };
            let tag = e.variants.iter().position(|(v, _)| v == name).ok_or_else(bad)?;
            let pv = match (&e.variants[tag].1, payload) {
                (Some(t), Some(x)) => Some(Rc::new(from_json(x, t, p)?)),
                (None, None) => None,
                _ => return Err(bad()),
            };
            Value::Variant(u16::try_from(tag).map_err(|_| bad())?, pv)
        }
        _ => return Err(bad()),
    })
}

/// Whether `v`, built outside the VM, has the shape of `ty`. Machine code
/// relies on declared types without looking at tags, so every value a host or
/// an embedder passes in is checked once, here. Task handles and functions
/// belong to a run and never come from outside.
///
/// No recursion. Each value's own tag and size are always looked at; only the
/// contents of a shared container are visited once per type.
pub fn conforms(v: &Value, ty: &Ty, p: &Program) -> bool {
    let mut seen: std::collections::HashSet<(*const u8, *const Ty)> = Default::default();
    // True when the contents at `at` still have to be visited as `t`.
    let mut first = |shared: bool, at: *const u8, t: &Ty| !shared || seen.insert((at, t as *const Ty));
    let mut todo: Vec<(&Value, &Ty)> = vec![(v, ty)];
    while let Some((v, ty)) = todo.pop() {
        match (v, ty) {
            (Value::Unit, Ty::Unit)
            | (Value::Int(_), Ty::Int)
            | (Value::Bool(_), Ty::Bool)
            | (Value::Str(_), Ty::Str)
            | (Value::Dur(_), Ty::Dur)
            | (Value::Secret(_), Ty::Secret(_)) => {}
            (Value::List(xs), Ty::List(t)) => {
                if first(Rc::strong_count(xs) > 1, Rc::as_ptr(xs) as *const u8, ty) {
                    todo.extend(xs.iter().map(|x| (x, &**t)));
                }
            }
            (Value::Map(m), Ty::Map(t)) => {
                if first(Rc::strong_count(m) > 1, Rc::as_ptr(m) as *const u8, ty) {
                    todo.extend(m.iter().map(|(_, x)| (x, &**t)));
                }
            }
            (Value::Tuple(xs), Ty::Tuple(ts)) if xs.len() == ts.len() => {
                if first(Rc::strong_count(xs) > 1, Rc::as_ptr(xs) as *const u8, ty) {
                    todo.extend(xs.iter().zip(ts));
                }
            }
            (Value::Record(xs), Ty::Record(n)) => {
                let Some(r) = p.record(n).filter(|r| r.fields.len() == xs.len()) else { return false };
                if first(Rc::strong_count(xs) > 1, Rc::as_ptr(xs) as *const u8, ty) {
                    todo.extend(xs.iter().zip(r.fields.iter().map(|(_, t)| t)));
                }
            }
            (Value::Variant(tag, payload), _) => {
                // The payload type this tag asks for; None = no such variant.
                let want: Option<Option<&Ty>> = match ty {
                    Ty::Option(t) => [None, Some(&**t)].get(*tag as usize).copied(),
                    Ty::Result(a, b) => [Some(&**a), Some(&**b)].get(*tag as usize).copied(),
                    Ty::Enum(n) => p.enum_def(n).and_then(|e| e.variants.get(*tag as usize)).map(|(_, t)| t.as_ref()),
                    _ => None,
                };
                match (payload, want) {
                    (None, Some(None)) => {}
                    // The payload is one value: it is queued like any other
                    // and its own tag is looked at again. Skipping it here is
                    // sound because address and payload type are both equal.
                    (Some(x), Some(Some(t))) => {
                        if first(Rc::strong_count(x) > 1, Rc::as_ptr(x) as *const u8, t) {
                            todo.push((x, t));
                        }
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
    }
    true
}

/// `[0, 1, .., k - 1]`, or None when there is no memory for it: the length is
/// the program's data and must not panic or abort.
pub(crate) fn int_range(k: i64) -> Option<Vec<Value>> {
    let n = usize::try_from(k.max(0)).ok()?;
    let mut v = Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.extend((0..k.max(0)).map(Value::Int));
    Some(v)
}

fn short(j: &J) -> String {
    let s = j.to_string();
    if s.chars().count() > 60 {
        format!("{}…", s.chars().take(60).collect::<String>())
    } else {
        s
    }
}

/// Move `n` values starting at `src` into a new `Rc<[Value]>` (a single
/// allocation; the source slots are left logically uninitialised).
///
/// # Safety
/// `src..src+n` are live values that the caller no longer drops.
#[allow(unsafe_code)]
pub(crate) unsafe fn rc_slice_take(src: *const Value, n: usize) -> Rc<[Value]> {
    let mut rc = Rc::<[Value]>::new_uninit_slice(n);
    let dst = Rc::get_mut(&mut rc).unwrap_unchecked();
    std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr() as *mut Value, n);
    rc.assume_init()
}

/// The elements of a tuple, moved out when this is the only reference.
pub(crate) fn rc_slice_each(mut xs: Rc<[Value]>, mut f: impl FnMut(Value)) {
    match Rc::get_mut(&mut xs) {
        Some(m) => {
            for x in m.iter_mut() {
                f(std::mem::replace(x, Value::Unit));
            }
        }
        None => {
            for x in xs.iter() {
                f(x.clone());
            }
        }
    }
}

/// Bitmask of tags with no heap ownership: Unit(0), Int(1), Bool(2), Dur(4), Task(10).
const PLAIN_MASK: u32 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 4) | (1 << 10);

/// Bitmask of owned tags whose `RcBox` pointer sits at value offset +8 with
/// `strong: usize` at `*(rc + 0)`: Str(3), List(5), Map(6), Tuple(7), Record(8).
/// Only used when `init_fast_rc_layout()` verified this exact layout in-process.
const SIMPLE_RC_MASK: u32 = (1 << 3) | (1 << 5) | (1 << 6) | (1 << 7) | (1 << 8);

static FAST_RC_LAYOUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Probe and cache whether the in-process `Value`/`Rc` layout matches
/// `SIMPLE_RC_MASK`. Called once from `Vm::new` so hot clone/drop helpers only
/// need a single relaxed load (no `OnceLock::get_or_init` branch).
pub(crate) fn init_fast_rc_layout() {
    if !FAST_RC_LAYOUT.load(std::sync::atomic::Ordering::Relaxed)
        && crate::native::data_layout().is_some_and(|l| l.fat_ptr == 8)
    {
        FAST_RC_LAYOUT.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[inline(always)]
fn fast_rc_layout() -> bool {
    FAST_RC_LAYOUT.load(std::sync::atomic::Ordering::Relaxed)
}

/// True when `*v` holds a plain (non-owning) value tag.
///
/// # Safety
/// `v` must point to an initialised `Value`.
#[allow(unsafe_code)]
#[inline(always)]
pub(crate) unsafe fn is_plain_ptr(v: *const Value) -> bool {
    let tag = *(v as *const u8);
    ((PLAIN_MASK >> (tag as u32)) & 1) != 0
}

/// Clone `*src` directly into uninitialised `*dst`. Plain tags copy raw bytes
/// inline; owned tags bump refcounts out of line without an intermediate copy.
///
/// # Safety
/// `src` is a live `Value`; `dst` is writable uninitialised memory not aliasing `src`.
#[allow(unsafe_code)]
#[inline(always)]
pub(crate) unsafe fn clone_into(dst: *mut Value, src: *const Value) {
    if is_plain_ptr(src) {
        std::ptr::copy_nonoverlapping(src, dst, 1);
    } else {
        clone_owned_into(dst, src);
    }
}

/// # Safety
/// Same as `clone_into`; `*src` must be an owned variant.
#[allow(unsafe_code)]
#[inline(never)]
unsafe fn clone_owned_into(dst: *mut Value, src: *const Value) {
    let tag = *(src as *const u8);
    if ((SIMPLE_RC_MASK >> (tag as u32)) & 1) != 0 && fast_rc_layout() {
        // SAFETY: `fast_rc_layout()` verified that Str/List/Map/Tuple/Record
        // store their `RcBox` pointer at +8 with `strong: usize` at offset 0.
        let rc = ((src as *const u8).add(8) as *const *mut usize).read();
        let c = *rc;
        if c == usize::MAX {
            std::process::abort();
        }
        *rc = c + 1;
        std::ptr::copy_nonoverlapping(src, dst, 1);
        return;
    }
    let v = match &*src {
        Value::Str(s) => Value::Str(Rc::clone(s)),
        Value::List(l) => Value::List(Rc::clone(l)),
        Value::Record(r) => Value::Record(Rc::clone(r)),
        Value::Map(m) => Value::Map(Rc::clone(m)),
        Value::Tuple(t) => Value::Tuple(Rc::clone(t)),
        Value::Variant(tag, p) => Value::Variant(*tag, p.clone()),
        Value::Secret(s) => Value::Secret(Rc::clone(s)),
        _ => unreachable!(),
    };
    dst.write(v);
}

/// Clone `*src` by value, copying plain tags inline.
///
/// # Safety
/// `src` points to a live `Value`.
#[allow(unsafe_code)]
#[inline(always)]
pub(crate) unsafe fn clone_fast(src: *const Value) -> Value {
    if is_plain_ptr(src) {
        src.read()
    } else {
        clone_owned(src)
    }
}

/// # Safety
/// `*src` must be an owned variant.
#[allow(unsafe_code)]
#[inline(never)]
unsafe fn clone_owned(src: *const Value) -> Value {
    let tag = *(src as *const u8);
    if ((SIMPLE_RC_MASK >> (tag as u32)) & 1) != 0 && fast_rc_layout() {
        let rc = ((src as *const u8).add(8) as *const *mut usize).read();
        let c = *rc;
        if c == usize::MAX {
            std::process::abort();
        }
        *rc = c + 1;
        return src.read();
    }
    match &*src {
        Value::Str(s) => Value::Str(Rc::clone(s)),
        Value::List(l) => Value::List(Rc::clone(l)),
        Value::Record(r) => Value::Record(Rc::clone(r)),
        Value::Map(m) => Value::Map(Rc::clone(m)),
        Value::Tuple(t) => Value::Tuple(Rc::clone(t)),
        Value::Variant(tag, p) => Value::Variant(*tag, p.clone()),
        Value::Secret(s) => Value::Secret(Rc::clone(s)),
        _ => unreachable!(),
    }
}

/// Drop `*p` in place, skipping plain tags inline without calling `drop_glue`.
///
/// # Safety
/// `p` points to a live `Value` that nothing else drops.
#[allow(unsafe_code)]
#[inline(always)]
pub(crate) unsafe fn drop_fast(p: *mut Value) {
    if !is_plain_ptr(p) {
        drop_owned(p);
    }
}

/// # Safety
/// `p` points to a live `Value`.
#[allow(unsafe_code)]
#[inline(never)]
pub(crate) unsafe fn drop_owned(p: *mut Value) {
    let tag = *(p as *const u8);
    if ((SIMPLE_RC_MASK >> (tag as u32)) & 1) != 0 && fast_rc_layout() {
        let rc = ((p as *const u8).add(8) as *const *mut usize).read();
        let c = *rc;
        if c > 1 {
            *rc = c - 1;
            return;
        }
    }
    std::ptr::drop_in_place(p);
}

/// Overwrite live `*dst` with `v`, skipping `drop_glue` when `*dst` is plain.
///
/// # Safety
/// `dst` points to a live `Value`.
#[allow(unsafe_code)]
#[inline(always)]
pub(crate) unsafe fn assign_fast(dst: *mut Value, v: Value) {
    if !is_plain_ptr(dst) {
        drop_owned(dst);
    }
    dst.write(v);
}

/// Concatenate two strings directly into a single `Rc<str>` allocation.
#[allow(unsafe_code)]
#[inline]
pub(crate) fn concat_str2(a: &str, b: &str) -> Rc<str> {
    let total = a.len() + b.len();
    let mut buf: Rc<[std::mem::MaybeUninit<u8>]> = Rc::new_uninit_slice(total);
    // SAFETY: `buf` was just created and has strong count 1.
    let dst = unsafe { Rc::get_mut(&mut buf).unwrap_unchecked() }.as_mut_ptr() as *mut u8;
    // SAFETY: `a.len() + b.len() == total`; `dst` is a fresh non-overlapping buffer.
    unsafe {
        std::ptr::copy_nonoverlapping(a.as_ptr(), dst, a.len());
        std::ptr::copy_nonoverlapping(b.as_ptr(), dst.add(a.len()), b.len());
        let bytes: Rc<[u8]> = buf.assume_init();
        Rc::from_raw(Rc::into_raw(bytes) as *const str)
    }
}

/// Concatenate a slice of `Value::Str` elements directly into one `Rc<str>`.
/// Caller has checked that every element is `Value::Str` and summed `total`.
#[allow(unsafe_code)]
#[inline]
pub(crate) fn concat_str_values(parts: &[Value], total: usize) -> Rc<str> {
    let mut buf: Rc<[std::mem::MaybeUninit<u8>]> = Rc::new_uninit_slice(total);
    // SAFETY: `buf` was just created and has strong count 1.
    let dst = unsafe { Rc::get_mut(&mut buf).unwrap_unchecked() }.as_mut_ptr() as *mut u8;
    let mut at = 0;
    for v in parts {
        let Value::Str(s) = v else { unreachable!() };
        // A wrong `total` from a caller must never write past the buffer.
        assert!(s.len() <= total - at, "concat_str_values: total too small");
        // SAFETY: checked above that `at + s.len() <= total`; `dst` is a fresh non-overlapping buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(s.as_ptr(), dst.add(at), s.len());
        }
        at += s.len();
    }
    // Every byte must be initialised before `assume_init`.
    assert_eq!(at, total, "concat_str_values: total too large");
    // SAFETY: every byte was written from valid UTF-8 strings.
    unsafe {
        let bytes: Rc<[u8]> = buf.assume_init();
        Rc::from_raw(Rc::into_raw(bytes) as *const str)
    }
}

/// Format an `i64` directly into a single `Rc<str>` without an intermediate `String`.
#[inline]
pub(crate) fn int_to_rc_str(n: i64) -> Rc<str> {
    let mut buf = [0u8; 24];
    let mut i = buf.len();
    let mut u = n.unsigned_abs();
    if u == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while u != 0 {
            i -= 1;
            buf[i] = b'0' + (u % 10) as u8;
            u /= 10;
        }
        if n < 0 {
            i -= 1;
            buf[i] = b'-';
        }
    }
    let s = std::str::from_utf8(&buf[i..]).expect("ascii digits");
    Rc::from(s)
}

/// `push` with copy-on-write. A shared list is copied into a buffer that
/// already has room for the new element (make_mut would copy with capacity =
/// length and then reallocate on the push itself).
#[inline(always)]
pub(crate) fn list_push(xs: &mut Rc<Vec<Value>>, x: Value) {
    if let Some(v) = Rc::get_mut(xs) {
        v.push(x);
        return;
    }
    list_push_cow(xs, x);
}

#[cold]
#[inline(never)]
fn list_push_cow(xs: &mut Rc<Vec<Value>>, x: Value) {
    let mut v = Vec::with_capacity((xs.len() + 1).next_power_of_two().max(4));
    v.extend(xs.iter().cloned());
    v.push(x);
    *xs = Rc::new(v);
}

#[cold]
#[inline(never)]
fn rc_detach_cold<T: Clone>(rc: &mut Rc<T>) {
    let _ = Rc::make_mut(rc);
}

/// Copy-on-write mutable access with the clone path outlined as cold so the
/// unique-owner fast path stays inline without calling `Rc::make_mut`.
#[allow(unsafe_code)]
#[inline(always)]
pub(crate) fn rc_mut<T: Clone>(rc: &mut Rc<T>) -> &mut T {
    if Rc::strong_count(rc) != 1 || Rc::weak_count(rc) != 0 {
        rc_detach_cold(rc);
    }
    // SAFETY: `rc_detach_cold` guarantees `strong_count == 1 && weak_count == 0`.
    unsafe { Rc::get_mut(rc).unwrap_unchecked() }
}

