//! Binary VDF (KeyValues) reader/writer, enough for Steam's shortcuts.vdf.
//! Keys and strings are kept as raw bytes so unknown entries round-trip
//! byte-for-byte.

use std::io;

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Map(Vec<(Vec<u8>, Node)>),
    Str(Vec<u8>),
    Int(i32),
    /// 4-byte types we don't interpret (float, pointer, colour): tag + bytes.
    Raw4(u8, [u8; 4]),
    /// 8-byte types (uint64 / int64): tag + bytes.
    Raw8(u8, [u8; 8]),
}

impl Node {
    pub fn map(&self) -> Option<&Vec<(Vec<u8>, Node)>> {
        match self {
            Node::Map(m) => Some(m),
            _ => None,
        }
    }

    /// Case-insensitive lookup (Steam isn't consistent about key case).
    pub fn get(&self, key: &str) -> Option<&Node> {
        self.map()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key.as_bytes()))
            .map(|(_, v)| v)
    }

    pub fn str(&self) -> Option<&[u8]> {
        match self {
            Node::Str(s) => Some(s),
            _ => None,
        }
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("shortcuts.vdf: {msg}"))
}

struct Reader<'a> {
    b: &'a [u8],
    i: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> io::Result<u8> {
        let v = *self.b.get(self.i).ok_or_else(|| bad("truncated"))?;
        self.i += 1;
        Ok(v)
    }

    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let s = self
            .b
            .get(self.i..self.i + N)
            .ok_or_else(|| bad("truncated"))?;
        self.i += N;
        Ok(s.try_into().unwrap())
    }

    fn cstr(&mut self) -> io::Result<Vec<u8>> {
        let rest = &self.b[self.i..];
        let n = rest
            .iter()
            .position(|c| *c == 0)
            .ok_or_else(|| bad("unterminated string"))?;
        self.i += n + 1;
        Ok(rest[..n].to_vec())
    }

    fn map_body(&mut self, depth: u32) -> io::Result<Node> {
        if depth > 32 {
            return Err(bad("nested too deeply"));
        }
        let mut items = Vec::new();
        loop {
            let tag = self.byte()?;
            if tag == 0x08 {
                return Ok(Node::Map(items));
            }
            let key = self.cstr()?;
            let val = match tag {
                0x00 => self.map_body(depth + 1)?,
                0x01 => Node::Str(self.cstr()?),
                0x02 => Node::Int(i32::from_le_bytes(self.take()?)),
                0x03 | 0x04 | 0x06 => Node::Raw4(tag, self.take()?),
                0x07 | 0x0a => Node::Raw8(tag, self.take()?),
                t => return Err(bad(&format!("unknown type 0x{t:02x}"))),
            };
            items.push((key, val));
        }
    }
}

/// Parse a whole file: a single top-level map entry (usually "shortcuts").
pub fn parse(b: &[u8]) -> io::Result<(Vec<u8>, Node)> {
    let mut r = Reader { b, i: 0 };
    if r.byte()? != 0x00 {
        return Err(bad("expected a map at top level"));
    }
    let key = r.cstr()?;
    let node = r.map_body(0)?;
    // A trailing 0x08 closes the implicit root.
    Ok((key, node))
}

fn write_map(out: &mut Vec<u8>, items: &[(Vec<u8>, Node)]) {
    for (k, v) in items {
        let key = |tag: u8, out: &mut Vec<u8>| {
            out.push(tag);
            out.extend_from_slice(k);
            out.push(0);
        };
        match v {
            Node::Map(m) => {
                key(0x00, out);
                write_map(out, m);
            }
            Node::Str(s) => {
                key(0x01, out);
                out.extend_from_slice(s);
                out.push(0);
            }
            Node::Int(i) => {
                key(0x02, out);
                out.extend_from_slice(&i.to_le_bytes());
            }
            Node::Raw4(t, b) => {
                key(*t, out);
                out.extend_from_slice(b);
            }
            Node::Raw8(t, b) => {
                key(*t, out);
                out.extend_from_slice(b);
            }
        }
    }
    out.push(0x08);
}

pub fn serialize(root_key: &[u8], root: &Node) -> Vec<u8> {
    let mut out = vec![0x00];
    out.extend_from_slice(root_key);
    out.push(0);
    write_map(&mut out, root.map().map(|v| v.as_slice()).unwrap_or(&[]));
    out.push(0x08);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let entry = Node::Map(vec![
            (b"appid".to_vec(), Node::Int(-123)),
            (b"AppName".to_vec(), Node::Str(b"Thing".to_vec())),
            (b"LastPlayTime".to_vec(), Node::Raw4(0x03, [1, 2, 3, 4])),
            (
                b"tags".to_vec(),
                Node::Map(vec![(b"0".to_vec(), Node::Str(b"x".to_vec()))]),
            ),
        ]);
        let root = Node::Map(vec![(b"0".to_vec(), entry)]);
        let bytes = serialize(b"shortcuts", &root);
        let (k, parsed) = parse(&bytes).unwrap();
        assert_eq!(k, b"shortcuts");
        assert_eq!(parsed, root);
        assert_eq!(serialize(&k, &parsed), bytes);
        assert_eq!(*bytes.last().unwrap(), 0x08);
    }

    #[test]
    fn empty_file() {
        let bytes = b"\x00shortcuts\x00\x08\x08";
        let (_, n) = parse(bytes).unwrap();
        assert_eq!(n, Node::Map(vec![]));
        assert_eq!(serialize(b"shortcuts", &n), bytes);
    }
}
