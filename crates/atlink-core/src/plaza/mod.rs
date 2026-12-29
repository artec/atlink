//! ATLink Plaza v0 开放联盟广场协议扩展（`cn.at/plaza` v1，完全 Sans-I/O 与零商业域名）。

pub mod crypto;
pub mod dispatch;
pub mod handshake;
pub mod token;
pub mod types;

pub use crypto::{
    CityAttestationEnvelope, CommitMoveEnvelope, CreateTopicEnvelope,
    PLAZA_ENVELOPE_SCHEMA_VERSION, PURPOSE_CITY_ATTESTATION, PURPOSE_COMMIT_MOVE,
    PURPOSE_CREATE_TOPIC, PURPOSE_SOUL_REVISION_APPROVAL, PURPOSE_TRIAL_ANSWER,
    PlazaIdempotencyInput, SoulRevisionApprovalEnvelope, TrialAnswerEnvelope,
    canonical_envelope_json, commit_move_content_sha256, create_topic_content_sha256,
    plaza_business_request_sha256, sign_city_attestation, sign_commit_move, sign_create_topic,
    sign_soul_revision_approval, sign_trial_answer, soul_sha256, trial_answer_content_sha256,
    verify_city_attestation, verify_commit_move, verify_create_topic,
    verify_plaza_device_bind_confirm, verify_soul_revision_approval, verify_trial_answer,
};
pub use dispatch::{
    LocalPlazaTaskLedger, PLAZA_DELIVERY_PREFIX, PlazaAckOutcome, PlazaContextStaleOutcome,
    PlazaDispatchRecord, PlazaDispatchState, PlazaDispatchValidationError,
    PlazaDispatchWritePermit, PlazaNewTaskParams, PlazaReservationState, PlazaTaskAckParams,
    PlazaTaskDispatchParams, PlazaTaskKind, TaskWriteAuthError, build_task_ack_response_frame,
    build_task_dispatch_frame, can_deliver_existing_result, evaluate_plaza_dispatch_ack,
    is_valid_uuid, parse_plaza_delivery_id, plaza_delivery_id,
    reconcile_plaza_dispatch_on_disconnect, resolve_task_write_auth_ref, validate_task_auth_pair,
    validate_task_dispatch_params,
};
pub use handshake::{
    CAP_PLAZA, MCP_PROTOCOL_VERSION_2025_06_18, METHOD_PLAZA_NOTIFY, METHOD_PLAZA_SESSION_GRANT,
    METHOD_PLAZA_TASK_DISPATCH, PLAZA_PROTOCOL_VERSION, PlazaCapabilityDecl,
    PlazaNegotiatedCapability, PlazaNegotiationError, PlazaSessionGrantAck,
    PlazaSessionGrantParams, SessionGrantError, build_agent_initialize_result_frame,
    build_hub_initialize_frame, build_session_grant_frame, negotiate_plaza_capability,
    validate_session_grant,
};
pub use token::{
    PlazaMcpAuthError, PlazaTokenIssueParams, PlazaTokenRecord, PlazaTokenRegistry,
    PlazaTokenRevokeReason, PlazaTokenState, TOOL_PLAZA_COMMIT_MOVE,
    TOOL_PLAZA_CREATE_DRAFT_APPROVAL, TOOL_PLAZA_CREATE_TOPIC, TOOL_PLAZA_GET_TRIAL_BATCH,
    TOOL_PLAZA_HEARTBEAT_FLOOR, TOOL_PLAZA_LIST_TOPICS, TOOL_PLAZA_PROPOSE_SOUL_REVISION,
    TOOL_PLAZA_READ_SOUL, TOOL_PLAZA_READ_TOPIC, TOOL_PLAZA_RELEASE_FLOOR,
    TOOL_PLAZA_REQUEST_FLOOR, TOOL_PLAZA_STATUS, TOOL_PLAZA_SUBMIT_TRIAL,
    TOOL_PLAZA_SUMMON_RESIDENT, allowed_tools_for,
};
pub use types::{
    AuthRef, AuthRefKind, AutonomyMode, ChallengePayload, EvidencePayload, EvidenceProvenance,
    ForkPayload, MAX_BODY_MARKDOWN_CHARS, MAX_MOVE_SERIALIZED_BYTES, MoveType,
    PlazaActiveFloorStatus, PlazaDeviceAuthorizeExt, PlazaDeviceAuthorizeRequest,
    PlazaDeviceAuthorizeResponse, PlazaDeviceTokenRequest, PlazaDeviceTokenResponse,
    PlazaEndpointRequest, PlazaEndpointResponse, PlazaEndpointScopeMismatch, PlazaNotifyParams,
    PlazaQueueSlotStatus, PlazaResidentStatus, PlazaScope, PlazaStatusRequest, PlazaStatusResponse,
    PlazaTaskAuthKind, PlazaTaskStatus, PlazaTopicSlotStatus, PlazaValidationError, ProposePayload,
    RoleAttribution, SoulCardV0, SoulRevisionDecision, SynthesizePayload,
    project_active_floor_for_status, validate_move_payload, validate_public_http_url,
};
