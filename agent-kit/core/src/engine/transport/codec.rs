use std::io::{Read, Write};

use super::envelope::Envelope;
use crate::error::{AgentError, Result};

pub const MAX_FRAME: usize = 16 * 1024 * 1024;

pub fn write_frame<W: Write + ?Sized>(w: &mut W, env: &Envelope) -> Result<()> {
    let body = serde_json::to_vec(env)?;
    if body.len() > MAX_FRAME {
        return Err(AgentError::Pipeline(format!("frame too large: {} bytes", body.len())));
    }
    w.write_all(&(body.len() as u32).to_be_bytes())?;
    w.write_all(&body)?;
    w.flush()?;
    Ok(())
}

/// 读一帧。对端在帧边界干净关闭时返回 `Ok(None)`。
pub fn read_frame<R: Read>(r: &mut R) -> Result<Option<Envelope>> {
    let mut len = [0u8; 4];
    if r.read(&mut len[..1])? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut len[1..])?;
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        return Err(AgentError::Pipeline(format!("frame too large: {n} bytes")));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body)?;
    Ok(Some(serde_json::from_slice(&body)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::transport::envelope::Kind;
    use serde_json::json;

    #[test]
    fn roundtrip() {
        let env = Envelope::request("c1", "llm", "complete", "t1", json!({"a": 1}));
        let mut buf = Vec::new();
        write_frame(&mut buf, &env).unwrap();
        let back = read_frame(&mut buf.as_slice()).unwrap().unwrap();
        assert_eq!(back, env);
        assert_eq!(back.kind, Kind::Request);
    }

    #[test]
    fn clean_eof_is_none() {
        let empty: &[u8] = &[];
        assert!(read_frame(&mut &*empty).unwrap().is_none());
    }

    #[test]
    fn truncated_frame_is_error() {
        let env = Envelope::response("c1", json!({}));
        let mut buf = Vec::new();
        write_frame(&mut buf, &env).unwrap();
        buf.truncate(buf.len() - 1);
        assert!(read_frame(&mut buf.as_slice()).is_err());
    }
}
