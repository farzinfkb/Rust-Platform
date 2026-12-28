//! The parts without HTTP: the messages of the protocol, text from outside, and tokens of a confirm.

mod confirm;
mod protocol;
mod text;

pub use confirm::{CONFIRM_TTL_SECS, ConfirmCaller, ConfirmRefusal, ConfirmToken, ConfirmTokens};
pub use protocol::{
    Classified, INTERNAL, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR,
    PROTOCOL_VERSIONS, Prompt, PromptArgument, PromptMessage, PromptResult, RESOURCE_NOT_FOUND,
    Resource, ResourceContents, ResourceTemplate, RpcError, RpcId, RpcRequest, ServerInfo,
    classify, negotiate, rpc_error, rpc_result,
};
pub use text::{
    Cut, DEFAULT_PAGE, MAX_PAGE, MESSAGE_TEXT_LIMIT, NAME_LIMIT, Page, Untrusted, capped,
    clean_text, cut, offset_page, untrusted,
};
