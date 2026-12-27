//! Only explicit user-selected paths enter this path. Commands received over
//! the network never trigger a local file read.
use super::*;
use base64::prelude::*;
use helmr_protocol::{MAX_ATTACHMENTS, MAX_UPLOAD, UPLOAD_CHUNK};
use std::{io::Read, os::unix::fs::OpenOptionsExt, path::Path};

#[derive(Default)]
pub(super) struct Batch {
    stored: Vec<String>,
    name: String,
    bytes: Vec<u8>,
    sent: usize,
    total: usize,
}

impl Batch {
    pub(super) fn next(
        &mut self,
        command: &mut Command,
        reply: Option<&Response>,
    ) -> io::Result<Option<Command>> {
        let Command::Send { attachments, .. } = command else {
            return Ok(None);
        };
        if attachments.len() > MAX_ATTACHMENTS {
            return Err(io::Error::other("附件数量过多"));
        }
        if let Some(reply) = reply {
            let value = reply
                .result
                .as_ref()
                .ok_or_else(|| io::Error::other("未能保存附件"))?;
            if value["offset"].as_u64() != Some(self.sent as u64) {
                return Err(io::Error::other("附件传输进度不匹配"));
            }
            if self.sent == self.bytes.len() {
                let path = value["path"]
                    .as_str()
                    .filter(|p| Path::new(p).is_absolute())
                    .ok_or_else(|| io::Error::other("后台未返回附件路径"))?;
                self.stored.push(path.to_owned());
                self.sent = 0;
                self.bytes.clear();
            }
        }
        let Some(source) = attachments.get(self.stored.len()) else {
            *attachments = std::mem::take(&mut self.stored);
            return Ok(None);
        };
        if self.sent == 0 {
            let path = Path::new(source);
            self.name = path
                .file_name()
                .and_then(|v| v.to_str())
                .filter(|_| path.is_absolute())
                .ok_or_else(|| io::Error::other("附件路径无效"))?
                .to_owned();
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)?;
            let meta = file.metadata()?;
            if !meta.is_file() || meta.len() > (MAX_UPLOAD - self.total) as u64 {
                return Err(io::Error::other("只能上传普通文件，合计不能超过 16 MiB"));
            }
            file.take((MAX_UPLOAD - self.total + 1) as u64)
                .read_to_end(&mut self.bytes)?;
            self.total += self.bytes.len();
            if self.total > MAX_UPLOAD {
                return Err(io::Error::other("附件合计不能超过 16 MiB"));
            }
        }
        let offset = self.sent;
        self.sent = (self.sent + UPLOAD_CHUNK).min(self.bytes.len());
        Ok(Some(Command::AttachmentPut {
            name: self.name.clone(),
            offset,
            data: BASE64_STANDARD.encode(&self.bytes[offset..self.sent]),
            last: self.sent == self.bytes.len(),
        }))
    }
}
