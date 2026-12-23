use super::scanner::*;
use super::spec::*;
use super::targets::*;
use super::*;


#[test]
fn number_reader_covers_the_whole_i64_range() {
    let read = |text: &str| nested_read_number(text.as_bytes(), 0).map(|(v, _)| v);
    assert_eq!(read("9223372036854775807"), Ok(Some(i64::MAX)));
    assert_eq!(read("-9223372036854775808"), Ok(Some(i64::MIN)));
    assert_eq!(read("1000000000000000000"), Ok(Some(1_000_000_000_000_000_000)));
    assert_eq!(read("9223372036854775808"), Err(()));
    assert_eq!(read("-9223372036854775809"), Err(()));
    assert_eq!(read("99999999999999999999999"), Err(()));
    assert_eq!(read("1.5"), Ok(None));
}

#[test]
fn spec_field_reads_a_list_entry_and_a_destructor_index() {
    let spec = b"stitle,lrows(o#12(iid,slabel)),icount";
    let title = nested_field_at(spec, 0);
    assert_eq!((title.kind, &spec[title.name_start..title.name_end], title.dtor), (b's', &b"title"[..], -1));
    let rows = nested_field_at(spec, title.end + 1);
    assert_eq!((rows.kind, &spec[rows.name_start..rows.name_end], rows.dtor), (b'l', &b"rows"[..], -1));
    let elem = &spec[rows.sub_start..rows.sub_end];
    assert_eq!(elem, b"o#12(iid,slabel)");
    let elem_field = nested_field_at(elem, 0);
    assert_eq!((elem_field.kind, elem_field.name_start, elem_field.name_end, elem_field.dtor), (b'o', 1, 1, 12));
    assert_eq!(&elem[elem_field.sub_start..elem_field.sub_end], b"iid,slabel");
    let count = nested_field_at(spec, rows.end + 1);
    assert_eq!((count.kind, &spec[count.name_start..count.name_end], count.end), (b'i', &b"count"[..], spec.len()));
}

#[test]
fn spec_field_reads_a_struct_under_a_list_with_its_index() {
    // a struct field inside a list element carries `#<k>` after its name
    let spec = b"scode,ogeo#3(ilat,slabel),ltags(s)";
    let geo = nested_field_at(spec, 6);
    assert_eq!((geo.kind, &spec[geo.name_start..geo.name_end], geo.dtor), (b'o', &b"geo"[..], 3));
    assert_eq!(&spec[geo.sub_start..geo.sub_end], b"ilat,slabel");
    let tags = nested_field_at(spec, geo.end + 1);
    assert_eq!((tags.kind, &spec[tags.sub_start..tags.sub_end]), (b'l', &b"s"[..]));
    // a list of lists nests the element form
    let grid = nested_field_at(b"lcells(l(i))", 0);
    assert_eq!(&b"lcells(l(i))"[grid.sub_start..grid.sub_end], b"l(i)");
}

#[test]
fn spec_field_reads_a_map_entry_and_a_map_element() {
    let spec = b"stitle,mscores(i),mrows(o#0(iid,slabel)),lgroups(m(i)),mnested(m(s))";
    let scores = nested_field_at(spec, 7);
    assert_eq!((scores.kind, &spec[scores.name_start..scores.name_end], &spec[scores.sub_start..scores.sub_end]), (b'm', &b"scores"[..], &b"i"[..]));
    let rows = nested_field_at(spec, scores.end + 1);
    assert_eq!((rows.kind, &spec[rows.sub_start..rows.sub_end]), (b'm', &b"o#0(iid,slabel)"[..]));
    let groups = nested_field_at(spec, rows.end + 1);
    assert_eq!((groups.kind, &spec[groups.sub_start..groups.sub_end]), (b'l', &b"m(i)"[..]));
    let elem = nested_field_at(&spec[groups.sub_start..groups.sub_end], 0);
    assert_eq!((elem.kind, elem.name_start, elem.name_end), (b'm', 1, 1));
    let nested = nested_field_at(spec, groups.end + 1);
    assert_eq!((nested.kind, &spec[nested.sub_start..nested.sub_end], nested.end), (b'm', &b"m(s)"[..], spec.len()));
    assert_eq!(nested_spec_field_count(spec), 5);
}

#[test]
fn map_member_paths_and_kind_words() {
    assert_eq!(nested_member_path(b"scores", b"bob"), b"scores.bob".to_vec());
    assert_eq!(nested_member_path(b"rows[1]", b"with space"), b"rows[1].with space".to_vec());
    assert_eq!(nested_kind_error_at(b'i', b"scores.bob"), b"expected int element: scores.bob".to_vec());
    assert_eq!(nested_kind_error_at(b'm', b"groups[1]"), b"expected map element: groups[1]".to_vec());
    assert_eq!(nested_prefixed_at(b"rows.b", b"missing string field: label"), b"rows.b: missing string field: label".to_vec());
    assert!(nested_elem_tag(b"m(i)") == crate::collections::list::ListTypeTag::Map);
    assert!(nested_elem_tag(b"o#2(iid)") == crate::collections::list::ListTypeTag::Struct);
    assert!(nested_elem_tag(b"l(s)") == crate::collections::list::ListTypeTag::List);
    assert!(nested_elem_tag(b"s") == crate::collections::list::ListTypeTag::String);
    assert!(nested_elem_tag(b"f") == crate::collections::list::ListTypeTag::Primitive);
    assert_eq!(NestedAbort::TooDeep.message(), NESTED_TOO_DEEP);
    assert_eq!(NestedAbort::Malformed.message(), b"invalid json object");
}

#[test]
fn spec_field_count_is_the_top_level_separators_plus_one() {
    assert_eq!(nested_spec_field_count(b""), 0);
    assert_eq!(nested_spec_field_count(b"iid"), 1);
    assert_eq!(nested_spec_field_count(b"iid,slabel"), 2);
    assert_eq!(nested_spec_field_count(b"scode,ogeo#3(ilat,slabel),ltags(s)"), 3);
    assert_eq!(nested_spec_field_count(b"lrows(o#0(iid,slabel))"), 1);
}

#[test]
fn element_errors_name_the_position_under_the_field() {
    assert_eq!(nested_element_error(b'i', b"xs", 2), b"expected int element: xs[2]".to_vec());
    assert_eq!(nested_element_error(b'o', b"rows", 0), b"expected object element: rows[0]".to_vec());
    assert_eq!(nested_element_prefixed(b"rows", 1, b"missing string field: name"), b"rows[1]: missing string field: name".to_vec());
    assert_eq!(nested_element_error(b'i', b"grid[1]", 3), b"expected int element: grid[1][3]".to_vec());
}

/// the float a text starts with and how many bytes it took.
fn read_float(text: &str) -> Option<(f64, usize)> {
    let (bits, end) = nested_read_float(text.as_bytes(), 0).ok()?;
    Some((f64::from_bits(bits as u64), end))
}

#[test]
fn a_float_takes_every_json_number_form() {
    for (text, value) in [
        ("1.5", 1.5),
        ("-2.25", -2.25),
        ("1e10", 1e10),
        ("2.5E-3", 2.5e-3),
        ("0e+1", 0.0),
        ("3", 3.0),
        ("-7", -7.0),
        ("1.7976931348623157e308", f64::MAX),
        ("5e-324", f64::from_bits(1)),
    ] {
        assert_eq!(read_float(text), Some((value, text.len())), "{text}");
    }
}

#[test]
fn negative_zero_keeps_its_sign() {
    let (value, _) = read_float("-0.0").unwrap();
    assert_eq!(value, 0.0);
    assert!(value.is_sign_negative());
}

#[test]
fn a_number_outside_the_json_grammar_is_refused_or_ends_early() {
    for text in ["1e309", "-1e309", "1e", "1e+", "1.", "-.5", ".5", "+5", "-", "", "1.e1"] {
        assert_eq!(read_float(text), None, "{text}");
    }
    // the caller finds the rest where a comma or a bracket belongs
    for (text, value, end) in [("1-2", 1.0, 1), ("1.2.3", 1.2, 3), ("010", 0.0, 1), ("-01", -0.0, 2), ("1+", 1.0, 1)] {
        assert_eq!(read_float(text), Some((value, end)), "{text}");
        let read = nested_read_number(text.as_bytes(), 0).map(|(_, at)| at);
        assert_eq!(read, Ok(end), "{text}");
    }
    for text in ["-", "+5", "", "-a"] {
        assert_eq!(nested_read_number(text.as_bytes(), 0), Err(()), "{text}");
    }
}

#[test]
fn a_string_refuses_a_control_byte() {
    assert!(nested_read_string(b"\"a\tb\"", 0).is_err());
    assert!(nested_read_string(b"\"a\nb\"", 0).is_err());
    assert!(nested_read_string(b"\"\x1f\"", 0).is_err());
    assert_eq!(nested_read_string(b"\"a \x7f\"", 0).unwrap().1, 5);
    // an escaped one is as bad
    assert!(nested_read_string(b"\"a\\\n\"", 0).is_err());
}

#[test]
fn float_bits_converts_a_span_or_refuses_it() {
    let doc = b"x:-0.0,1e309,2.5";
    let ptr = doc.as_ptr() as i64;
    unsafe {
        assert_eq!(pith_json_float_bits(ptr, 2, 6), (-0.0f64).to_bits() as i64);
        assert_eq!(pith_json_float_bits(ptr, 7, 12), JSON_FLOAT_REFUSED);
        assert_eq!(pith_json_float_bits(ptr, 13, 16), 2.5f64.to_bits() as i64);
        assert_eq!(pith_json_float_bits(ptr, 13, 13), JSON_FLOAT_REFUSED);
        assert_eq!(pith_json_float_bits(0, 0, 1), JSON_FLOAT_REFUSED);
    }
    assert!(f64::from_bits(JSON_FLOAT_REFUSED as u64).is_nan());
}

#[test]
fn nested_decode_handles_structs_with_more_than_64_fields() {
    // 70 integer fields: previously `1u64 << idx` wrapped/panicked past 63.
    let mut spec = Vec::new();
    let mut doc = Vec::from(&b"{"[..]);
    for i in 0..70usize {
        if i > 0 {
            spec.push(b',');
            doc.push(b',');
        }
        spec.extend_from_slice(format!("if{i}").as_bytes());
        doc.extend_from_slice(format!("\"f{i}\":{i}").as_bytes());
    }
    doc.push(b'}');
    let dtors = DtorTable(&[]);
    unsafe {
        let struct_ptr = crate::runtime_core::pith_struct_alloc(70);
        assert_ne!(struct_ptr, 0);
        let target = ObjectTarget::from_raw(&spec, struct_ptr);
        assert_eq!(nested_fill_from_input(&doc, target, false, &dtors), Ok(()));
        let base = struct_ptr as *const i64;
        for i in 0..70usize {
            assert_eq!(*base.add(i), i as i64);
        }
        // Missing field #69 must be reported, not aliased onto field #5.
        let mut missing_doc = Vec::from(&b"{"[..]);
        for i in 0..69usize {
            if i > 0 {
                missing_doc.push(b',');
            }
            missing_doc.extend_from_slice(format!("\"f{i}\":{i}").as_bytes());
        }
        missing_doc.push(b'}');
        let target2 = ObjectTarget::from_raw(&spec, struct_ptr);
        let err = nested_fill_from_input(&missing_doc, target2, false, &dtors).unwrap_err();
        assert_eq!(err, b"missing int field: f69");
        crate::pith_struct_release(struct_ptr);
    }
}

#[test]
fn pith_json_format_float_handles_specials_and_lossless_roundtrip() {
    let cases: &[(f64, &str)] = &[
        (f64::NAN, "null"),
        (f64::INFINITY, "null"),
        (f64::NEG_INFINITY, "null"),
        (0.0, "0"),
        (-0.0, "0"),
        (42.0, "42"),
        (1e-7, "1e-7"),
        (0.1 + 0.2, "0.30000000000000004"),
    ];
    for &(val, expected) in cases {
        let ptr = super::pith_json_format_float(val.to_bits() as i64);
        assert!(!ptr.is_null());
        let got = unsafe { std::ffi::CStr::from_ptr(ptr).to_str().unwrap().to_owned() };
        unsafe { crate::pith_cstring_release(ptr) };
        assert_eq!(got, expected, "for float {val:?}");
    }
    for val in [f64::MAX, f64::MIN_POSITIVE, -1.2345678901234567e-100, 1e21] {
        let ptr = super::pith_json_format_float(val.to_bits() as i64);
        let got = unsafe { std::ffi::CStr::from_ptr(ptr).to_str().unwrap().to_owned() };
        unsafe { crate::pith_cstring_release(ptr) };
        let reparsed: f64 = got.parse().expect("valid JSON float");
        assert_eq!(reparsed.to_bits(), val.to_bits(), "round-trip for {got}");
    }
}

#[test]
fn nested_fill_map_handles_many_mismatched_and_overridden_keys_in_order() {
    // Construct a Map[String, Int] inside a struct field `m` with 2000 bad keys
    // where the first bad key is later overridden by a valid int, verifying both
    // linear-time tracking and document-order reporting of the earliest surviving error.
    let mut doc = Vec::from(&b"{\"m\":{\"k0\":\"bad\",\"k1\":\"err1\""[..]);
    for i in 2..2000usize {
        doc.extend_from_slice(format!(",\"k{i}\":\"bad{i}\"").as_bytes());
    }
    doc.extend_from_slice(b",\"k0\":42}}");
    let spec = b"mm(i)";
    let dtors = DtorTable(&[]);
    unsafe {
        let struct_ptr = crate::runtime_core::pith_struct_alloc(1);
        assert_ne!(struct_ptr, 0);
        let target = ObjectTarget::from_raw(spec, struct_ptr);
        let err = nested_fill_from_input(&doc, target, false, &dtors).unwrap_err();
        assert_eq!(err, b"expected int element: m.k1");
        let map_handle = *(struct_ptr as *const i64);
        if map_handle != 0 {
            crate::collections::map::pith_map_release_handle(map_handle);
        }
        crate::pith_struct_release(struct_ptr);
    }
}

#[test]
fn nested_fill_two_level_map_large_outer_key_does_not_amplify_memory() {
    // Regression for R-C2: a 32 KiB outer map key paired with 4,000 mismatched
    // inner keys used to format and retain 4,000 x 32 KiB (~128 MiB) error
    // messages simultaneously in `deferred`. With compact relative `MemberErr`
    // entries, only the single winning error is formatted with the outer key.
    let big_key = "A".repeat(32 * 1024);
    let mut doc = Vec::with_capacity(64 * 1024);
    doc.extend_from_slice(b"{\"m\":{\"");
    doc.extend_from_slice(big_key.as_bytes());
    doc.extend_from_slice(b"\":{\"k0\":\"bad\"");
    for i in 1..4000usize {
        doc.extend_from_slice(format!(",\"k{i}\":\"x\"").as_bytes());
    }
    doc.extend_from_slice(b"}}}");
    let spec = b"mm(m(i))";
    let dtors = DtorTable(&[]);
    let expected = format!("expected int element: m.{big_key}.k0");
    unsafe {
        let struct_ptr = crate::runtime_core::pith_struct_alloc(1);
        assert_ne!(struct_ptr, 0);
        let target = ObjectTarget::from_raw(spec, struct_ptr);
        let err = nested_fill_from_input(&doc, target, false, &dtors).unwrap_err();
        assert_eq!(err, expected.as_bytes());
        let map_handle = *(struct_ptr as *const i64);
        if map_handle != 0 {
            crate::collections::map::pith_map_release_handle(map_handle);
        }
        crate::pith_struct_release(struct_ptr);
    }
}
