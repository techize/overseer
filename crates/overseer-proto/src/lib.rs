//! Wire protocol and shared path helpers for the Overseer daemon and its clients.

pub mod build;
pub mod client;
pub mod frame;
pub mod git;
pub mod handback;
pub mod msg;
pub mod paths;
pub mod settings;
pub mod spool;
pub mod usage;

pub use build::{
    build_from_plist, build_notice, build_of_exe, compare_builds, current_build, local_hhmm,
    BuildOrder, DEV_BUILD,
};
pub use client::Client;
pub use frame::{
    read_frame, undecodable_request, write_frame, Frame, UndecodableRequest, MAX_FRAME,
};
pub use msg::{
    age_text, owned_by_message, owner_in_refusal, running_sessions_count, running_sessions_text,
    slot_name, Activity, ActivityKind, AnsweredBy, Approval, ApprovalDecision, Approvals, Ask,
    AskKind, AskReply, AskState, AttentionItem, AttentionKind, AttentionView, BashCheck, BoardView,
    BrainRun, BrainView, BuildState, ChildBead, Claim, ClaimKind, Compaction, CoordView,
    DaemonInfo, DayDraft, DayProblem, DayRow, DayStretch, DayView, DoneCheck, EnvName, EpicHours,
    EscalatedWhy, Event, ExpectedApproval, HookEvent, HookKind, ItemDetail, ItemKind, ItemLink,
    Kickoff, KickoffDecision, KickoffState, LockView, NotesRemote, Notice, Plan, PlanDecision,
    PlanRecord, PlanSlot, PlanState, PlanTarget, PlanWorktree, PullRequest, QueueEntry, QueueState,
    RanCommand, ReentryCard, RefusedBy, RefusedCall, Relay, RelayKind, RelayState, Report,
    ReportKind, Request, Response, SelfReport, Sender, SideRemark, SlotCoord, SlotId, SlotInfo,
    SlotState, SourceStatus, Span, SpanKind, SprintDay, Stage, Stamped, StartDraft, StepState,
    Summary, TicketMinutes, TicketUsage, TokenKind, Wait, WorkItem, WorkView, WriteCheck,
    CHECK_ENV, EVENT_TYPES, JIRA_OFF, PRS_OFF, STEP_NAMES, UNKNOWN_STATUS,
};
pub use usage::{Limit, Usage};
