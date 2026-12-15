//! The base protocol of LSP: `Content-Length: N\r\n\r\n` and N bytes of JSON.

use std::io::{self, BufRead, Write};

use serde_json::Value;

/// The next message, or None at the end of the input.
///
/// # Errors
///
/// Returns an error when the input breaks off inside a message, or the header or the JSON is not valid.
pub fn read_message<R: BufRead>(input: &mut R) -> io::Result<Option<Value>> {
	let mut length: Option<usize> = None;
	loop {
		let mut line = String::new();
		if input.read_line(&mut line)? == 0 {
			return Ok(None);
		}
		let line = line.trim_end_matches(['\r', '\n']);
		if line.is_empty() {
			break;
		}
		if let Some((name, value)) = line.split_once(':')
			&& name.eq_ignore_ascii_case("content-length")
		{
			length = value.trim().parse().ok();
		}
	}
	let length =
		length.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no Content-Length"))?;
	let mut body = vec![0; length];
	input.read_exact(&mut body)?;
	serde_json::from_slice(&body)
		.map(Some)
		.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Write one message and flush.
///
/// # Errors
///
/// Returns the error of the writer.
pub fn write_message<W: Write>(output: &mut W, message: &Value) -> io::Result<()> {
	let body = serde_json::to_vec(message)?;
	write!(output, "Content-Length: {}\r\n\r\n", body.len())?;
	output.write_all(&body)?;
	output.flush()
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	#[test]
	fn a_message_survives_a_round_trip() {
		let mut wire = Vec::new();
		write_message(
			&mut wire,
			&json!({"jsonrpc": "2.0", "id": 1, "method": "x", "params": {"s": "日本語"}}),
		)
		.unwrap();
		write_message(&mut wire, &json!({"jsonrpc": "2.0", "method": "y"})).unwrap();
		let mut input = io::BufReader::new(wire.as_slice());
		assert_eq!(
			read_message(&mut input).unwrap().unwrap()["params"]["s"],
			"日本語"
		);
		assert_eq!(read_message(&mut input).unwrap().unwrap()["method"], "y");
		assert!(read_message(&mut input).unwrap().is_none());
	}
}
