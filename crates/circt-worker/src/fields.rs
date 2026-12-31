//! Work around the FIRRTL bundle printer in CIRCT 1.143. It writes bare
//! identifiers like $ready and data-in. Both the MLIR lexer and the assembly
//! fallback in bytecode reject these spellings. For escaped names the caller
//! requests generic MLIR assembly: subfield ops use numeric indices and
//! only the bundle type needs correction. Preserve every source location.

pub(super) fn quote_fields(input: Vec<u8>) -> Vec<u8> {
    if input.starts_with(b"ML\xefR") {
        return input;
    }
    let mut output = Vec::new();
    let mut copied = 0;
    let mut i = 0;
    let mut types = Vec::new();
    while i < input.len() {
        let byte = input[i];
        i += 1;
        match byte {
            b'"' => {
                while i < input.len() {
                    let next = input[i];
                    i += 1;
                    match next {
                        b'\\' => i += 1,
                        b'"' => break,
                        _ => {}
                    }
                }
                continue;
            }
            b'/' if input.get(i) == Some(&b'/') => {
                while i < input.len() && input[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'<' => types.push(input[..i].ends_with(b"bundle<")),
            b'>' => {
                types.pop();
                continue;
            }
            b',' => {}
            _ => continue,
        }
        if types.last() != Some(&true) {
            continue;
        }
        while input.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        let start = i;
        while input
            .get(i)
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'-'))
        {
            i += 1;
        }
        let field = &input[start..i];
        if (field.starts_with(b"$") || field.contains(&b'-'))
            && (input[i..].starts_with(b":") || input[i..].starts_with(b" flip:"))
        {
            output.extend_from_slice(&input[copied..start]);
            output.push(b'"');
            output.extend_from_slice(field);
            output.push(b'"');
            copied = i;
        }
    }
    if copied == 0 {
        return input;
    }
    output.extend_from_slice(&input[copied..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_flipped_fields_strings_and_comments() {
        let text = br#"// !firrtl.bundle<$x: uint<1>>
!firrtl.bundle<$x flip: bundle<a-b: uint<1>>, "1st": uint<8>, z: vector<bundle<$q: uint<1>>, 3>>
loc("!firrtl.bundle<$x: uint<8>>":9:3)"#;
        let expected = br#"// !firrtl.bundle<$x: uint<1>>
!firrtl.bundle<"$x" flip: bundle<"a-b": uint<1>>, "1st": uint<8>, z: vector<bundle<"$q": uint<1>>, 3>>
loc("!firrtl.bundle<$x: uint<8>>":9:3)"#;
        assert_eq!(quote_fields(text.to_vec()), expected);
        assert_eq!(quote_fields(expected.to_vec()), expected);
    }

    #[test]
    fn bytecode_is_opaque() {
        let input = b"ML\xefR!firrtl.bundle<$name: uint<8>>";
        assert_eq!(quote_fields(input.to_vec()), input);
    }
}
