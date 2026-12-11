//! Which lane each wire message takes (docs/control-plane.md §3.1, §4.2).

use c6_proto::{HeadMsg, LinkChunk, WorkerMsg, head_msg, worker_msg};
use prost::Message as _;

use crate::{Class, Message};

impl Message for WorkerMsg {
    fn class(&self) -> Class {
        use worker_msg::Msg;
        match &self.msg {
            None | Some(Msg::Hello(_) | Msg::Ping(_) | Msg::CredentialRequest(_) | Msg::Credit(_) | Msg::ControlOpen(_)) => Class::Control,
            Some(Msg::HeadCall(c)) if c6_proto::is_control_call(&c.method) => Class::Control,
            Some(Msg::HeadCall(_) | Msg::RpcResponse(_) | Msg::SpecPull(_) | Msg::ClaudeAuth(_)) => Class::Interactive,
            // Streamed output shares its session's flow with the events that
            // record it: the last delta must never arrive after its message.
            Some(Msg::Events(_) | Msg::Ephemeral(_) | Msg::Rejected(_)) => Class::Durable,
            Some(Msg::MachineSample(_)) => Class::Bulk,
            // Chunks are made inside the outbox, never queued from outside.
            Some(Msg::Chunk(_)) => Class::Bulk,
        }
    }

    fn key(&self) -> String {
        use worker_msg::Msg;
        match &self.msg {
            Some(Msg::Events(b)) => b.session_id.clone(),
            Some(Msg::Ephemeral(e)) => e.session_id.clone(),
            Some(Msg::Rejected(r)) => r.session_id.clone(),
            Some(Msg::SpecPull(p)) => p.session_id.clone(),
            Some(Msg::ClaudeAuth(r)) => r.session_id.clone(),
            // Replies keep one order: a caller may depend on it.
            Some(Msg::RpcResponse(_)) => "rpc".into(),
            Some(Msg::HeadCall(_)) => "call".into(),
            Some(Msg::MachineSample(_)) => "machine".into(),
            _ => String::new(),
        }
    }

    fn wire_len(&self) -> usize {
        self.encoded_len()
    }

    fn encode_whole(&self) -> Option<Vec<u8>> {
        Some(self.encode_to_vec())
    }

    fn from_chunk(chunk: LinkChunk) -> Self {
        WorkerMsg { msg: Some(worker_msg::Msg::Chunk(chunk)) }
    }
}

/// The class of a message from the head.
pub fn head_msg_class(m: &HeadMsg) -> Class {
    use head_msg::Msg;
    match &m.msg {
        None
        | Some(Msg::Welcome(_) | Msg::Pong(_) | Msg::Credential(_) | Msg::RestartExpected(_) | Msg::Credit(_) | Msg::ConfigChanged(_)) => {
            Class::Control
        }
        // All of a session's commands share a class, so they stay in order.
        Some(Msg::Command(_) | Msg::RpcRequest(_) | Msg::HeadCallReply(_) | Msg::SpecReply(_)) => Class::Interactive,
        Some(Msg::Ack(_)) => Class::Durable,
        Some(Msg::Chunk(_)) => Class::Bulk,
    }
}

/// What the head writes: messages, or the status that ends the stream.
impl Message for Result<HeadMsg, tonic::Status> {
    fn class(&self) -> Class {
        match self {
            Ok(m) => head_msg_class(m),
            Err(_) => Class::Control,
        }
    }

    fn key(&self) -> String {
        use head_msg::Msg;
        match self {
            Ok(HeadMsg { msg: Some(Msg::Command(c)) }) => c.session_id.clone(),
            Ok(HeadMsg { msg: Some(Msg::Ack(a)) }) => a.session_id.clone(),
            Ok(HeadMsg { msg: Some(Msg::SpecReply(r)) }) => r.session_id.clone(),
            // Ordered: a kit job's registration precedes its cancellation.
            Ok(HeadMsg { msg: Some(Msg::RpcRequest(_)) }) => "rpc".into(),
            Ok(HeadMsg { msg: Some(Msg::HeadCallReply(_)) }) => "call".into(),
            _ => String::new(),
        }
    }

    fn wire_len(&self) -> usize {
        match self {
            Ok(m) => m.encoded_len(),
            Err(s) => s.message().len() + 16,
        }
    }

    fn encode_whole(&self) -> Option<Vec<u8>> {
        self.as_ref().ok().map(|m| m.encode_to_vec())
    }

    fn from_chunk(chunk: LinkChunk) -> Self {
        Ok(HeadMsg { msg: Some(head_msg::Msg::Chunk(chunk)) })
    }
}
