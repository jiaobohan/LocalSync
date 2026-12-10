//! 文件数据面：每文件一条双向流，帧头为 `u32` 大端长度前缀。
//!
//! 规格：`doc/Protocol.md` 第六节。数据面只传文件字节，不经过 bincode；
//! 控制流只交换 `FileOpen/Accept/Done/Abort`。本模块自带上限校验与
//! 背压（QUIC 流控由 `quinn` 负责，读取节奏由调用方决定）。

use quinn::{RecvStream, SendStream, VarInt};

use localsync_proto::{
    FILE_FRAME_HEADER_BYTES, MAX_FILE_CHUNK_BYTES, decode_file_frame_header,
    encode_file_frame_header,
};

use crate::{Result, TransportError};

/// 把 `quinn` 的写错误映射成传输错误：对端 reset 单独成一个变体。
fn write_error(error: quinn::WriteError) -> TransportError {
    match error {
        quinn::WriteError::Stopped(_) => TransportError::StreamAborted,
        other => TransportError::write(other),
    }
}

/// 一条文件数据流。
///
/// 两端都可以打开 / 接受双向流；M5 的拉取流程由源端打开、拉取方接受。
/// 发送侧写完最后一个字节后调用 [`DataStream::finish`] 发送 FIN。
#[derive(Debug)]
pub struct DataStream {
    send: SendStream,
    recv: RecvStream,
}

impl DataStream {
    pub(crate) fn new(send: SendStream, recv: RecvStream) -> Self {
        Self { send, recv }
    }

    /// 发送一个数据帧。载荷长度必须在 `1..=` [`MAX_FILE_CHUNK_BYTES`]。
    ///
    /// 对端 reset / stop 这条流时返回 [`TransportError::StreamAborted`]：拉取方
    /// 中止本轮后会清空预取，源端据此跳过该文件而不是拆掉整条会话。
    pub async fn send_frame(&mut self, payload: &[u8]) -> Result<()> {
        let header = encode_file_frame_header(payload.len())?;
        self.send.write_all(&header).await.map_err(write_error)?;
        self.send.write_all(payload).await.map_err(write_error)?;
        Ok(())
    }

    /// 接收一个数据帧；对端在帧边界正常关闭时返回 `None`。
    ///
    /// 帧头或载荷中途断开、声明长度为零 / 超限都返回错误，
    /// 调用方必须按传输失败处理，不得把已收到的部分当作完整文件。
    pub async fn recv_frame(&mut self) -> Result<Option<Vec<u8>>> {
        let mut buffer = Vec::new();
        match self.recv_frame_into(&mut buffer).await? {
            Some(len) => {
                buffer.truncate(len);
                Ok(Some(buffer))
            }
            None => Ok(None),
        }
    }

    /// 同 [`DataStream::recv_frame`]，但把载荷写进调用方缓冲区。
    ///
    /// 返回的 `len` 之前的字节属于本帧。缓冲区只增不减（复用容量），
    /// 循环收帧时避免每帧一次 1 MiB 的分配与清零：小文件与大批量拉取下，
    /// 这部分是纯开销。
    pub async fn recv_frame_into(&mut self, buffer: &mut Vec<u8>) -> Result<Option<usize>> {
        let mut header = [0_u8; FILE_FRAME_HEADER_BYTES];
        match self.recv.read_exact(&mut header).await {
            Ok(()) => {}
            Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
            Err(quinn::ReadExactError::FinishedEarly(read)) => {
                return Err(TransportError::TruncatedFileFrame {
                    expected: FILE_FRAME_HEADER_BYTES,
                    actual: read,
                });
            }
            Err(error) => return Err(TransportError::read(error)),
        }

        let len = decode_file_frame_header(header)?;
        if buffer.len() < len {
            buffer.resize(len, 0);
        }
        match self.recv.read_exact(&mut buffer[..len]).await {
            Ok(()) => Ok(Some(len)),
            Err(quinn::ReadExactError::FinishedEarly(read)) => {
                Err(TransportError::TruncatedFileFrame {
                    expected: len,
                    actual: read,
                })
            }
            Err(error) => Err(TransportError::read(error)),
        }
    }

    /// 发送 FIN，表示本次文件数据已全部写完。
    pub fn finish(&mut self) -> Result<()> {
        self.send.finish().map_err(|_| TransportError::StreamClosed)
    }

    /// 中止两个方向（出错 / 取消时清理流状态）。
    pub fn reset(&mut self) {
        let _ = self.send.reset(VarInt::from_u32(0));
        let _ = self.recv.stop(VarInt::from_u32(0));
    }

    /// 单帧载荷上限。
    #[must_use]
    pub const fn max_chunk_bytes() -> usize {
        MAX_FILE_CHUNK_BYTES
    }
}
