//! The shop's catalog: its notification kinds, broadcast audiences and link prefix.

use kit_http::i18n::Locale;
use mod_inbox::{AudienceFilter, InboxCatalog};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    InvoicePaid,
    OrderStatusChanged,
    OrderDelivered,
    OrderRefunded,
    WalletTopupSucceeded,
    TicketReplied,
    FxPaid,
    FxDone,
    FxFailed,
    /// A completed order is about to expire (decisions §58).
    OrderExpiryReminder,
    /// You invited someone and their first purchase earned you a reward.
    ReferralInviterRewarded,
    /// Your first purchase earned you a referral reward.
    ReferralRefereeRewarded,
    /// The welcome voucher was granted to you.
    WelcomeVoucher,
    /// Support replaced your phone number or e-mail (decisions §64).
    ContactChangedByStaff,
    /// A staff broadcast (title and body are the author's text, not localized).
    Broadcast,
    /// A staff message to chosen users (decisions §90). `params` holds the author's plain-text
    /// `title` and `body`; they are shown as written, not localized, and are never HTML.
    StaffMessage,
    /// A staff member asked for leave; told to the approvers (decisions §101).
    HrLeaveRequested,
    /// A pending leave request was withdrawn by its owner; told to the approvers (decisions §101).
    HrLeaveCancelled,
    /// A manager approved or rejected your leave request (decisions §101).
    HrLeaveDecided,
    /// An HR announcement was posted; `params` holds the author's `title` (decisions §101).
    HrAnnouncement,
    /// A proposal you made was decided or expired (decisions §107). `params` holds the
    /// `proposal_id`, the final `status` and the `proposal_kind` token.
    ProposalDecided,
}

impl NotificationKind {
    pub const ALL: [NotificationKind; 21] = [
        NotificationKind::InvoicePaid,
        NotificationKind::OrderStatusChanged,
        NotificationKind::OrderDelivered,
        NotificationKind::OrderRefunded,
        NotificationKind::WalletTopupSucceeded,
        NotificationKind::TicketReplied,
        NotificationKind::FxPaid,
        NotificationKind::FxDone,
        NotificationKind::FxFailed,
        NotificationKind::OrderExpiryReminder,
        NotificationKind::ReferralInviterRewarded,
        NotificationKind::ReferralRefereeRewarded,
        NotificationKind::WelcomeVoucher,
        NotificationKind::ContactChangedByStaff,
        NotificationKind::Broadcast,
        NotificationKind::StaffMessage,
        NotificationKind::HrLeaveRequested,
        NotificationKind::HrLeaveCancelled,
        NotificationKind::HrLeaveDecided,
        NotificationKind::HrAnnouncement,
        NotificationKind::ProposalDecided,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            NotificationKind::InvoicePaid => "invoice_paid",
            NotificationKind::OrderStatusChanged => "order_status_changed",
            NotificationKind::OrderDelivered => "order_delivered",
            NotificationKind::OrderRefunded => "order_refunded",
            NotificationKind::WalletTopupSucceeded => "wallet_topup_succeeded",
            NotificationKind::TicketReplied => "ticket_replied",
            NotificationKind::FxPaid => "fx_paid",
            NotificationKind::FxDone => "fx_done",
            NotificationKind::FxFailed => "fx_failed",
            NotificationKind::OrderExpiryReminder => "order_expiry_reminder",
            NotificationKind::ReferralInviterRewarded => "referral_inviter_rewarded",
            NotificationKind::ReferralRefereeRewarded => "referral_referee_rewarded",
            NotificationKind::WelcomeVoucher => "welcome_voucher",
            NotificationKind::ContactChangedByStaff => "contact_changed_by_staff",
            NotificationKind::Broadcast => "broadcast",
            NotificationKind::StaffMessage => "staff_message",
            NotificationKind::HrLeaveRequested => "hr_leave_requested",
            NotificationKind::HrLeaveCancelled => "hr_leave_cancelled",
            NotificationKind::HrLeaveDecided => "hr_leave_decided",
            NotificationKind::HrAnnouncement => "hr_announcement",
            NotificationKind::ProposalDecided => "proposal_decided",
        }
    }

    pub fn parse(s: &str) -> Option<NotificationKind> {
        NotificationKind::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    /// Every signed-in user.
    All,
    /// Users without the reseller permission.
    Customers,
    /// Users with the reseller permission.
    Resellers,
}

impl Audience {
    pub fn as_str(self) -> &'static str {
        match self {
            Audience::All => "all",
            Audience::Customers => "customers",
            Audience::Resellers => "resellers",
        }
    }

    pub fn parse(s: &str) -> Option<Audience> {
        [Audience::All, Audience::Customers, Audience::Resellers]
            .into_iter()
            .find(|a| a.as_str() == s)
    }
}

/// Permission carried by the `reseller` role (mod-reseller); decides the `resellers`/`customers`
/// broadcast audiences.
pub const RESELLER_PERMISSION: &str = "reseller.access";

/// The shop's inbox catalog.
#[derive(Debug, Clone, Copy, Default)]
pub struct Catalog;

const AUDIENCES: [Audience; 3] = [Audience::All, Audience::Customers, Audience::Resellers];

impl InboxCatalog for Catalog {
    type Kind = NotificationKind;
    type Audience = Audience;

    const LINK_PREFIX: &'static str = "/panel/";

    fn kinds() -> &'static [NotificationKind] {
        &NotificationKind::ALL
    }

    fn kind_key(kind: NotificationKind) -> &'static str {
        kind.as_str()
    }

    fn broadcast() -> NotificationKind {
        NotificationKind::Broadcast
    }

    fn staff_message() -> NotificationKind {
        NotificationKind::StaffMessage
    }

    fn render(kind: NotificationKind, params: &Value, locale: Locale) -> (String, String) {
        super::render::render(kind, params, locale)
    }

    fn audiences() -> &'static [Audience] {
        &AUDIENCES
    }

    fn audience_key(audience: Audience) -> &'static str {
        audience.as_str()
    }

    fn audience_filter(audience: Audience) -> AudienceFilter {
        match audience {
            Audience::All => AudienceFilter::All,
            Audience::Customers => AudienceFilter::LacksPermission(RESELLER_PERMISSION),
            Audience::Resellers => AudienceFilter::HasPermission(RESELLER_PERMISSION),
        }
    }

    fn notification_example() -> Value {
        notification_example()
    }
}

fn notification_example() -> Value {
    json!({
        "id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a60",
        "kind": "invoice_paid",
        "source": "personal",
        "title": "Invoice paid",
        "body": "Invoice INV-1042 for 1,250,000 toman was paid.",
        "link": "/panel/invoices/0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a61",
        "created_at": "2026-12-13T10:15:00Z",
        "read_at": null,
        "params": {"invoice_id": "0194f0a2-7b1c-7c3e-9a55-3f1d2e4b5a61", "number": "INV-1042", "total": "12500000"}
    })
}
