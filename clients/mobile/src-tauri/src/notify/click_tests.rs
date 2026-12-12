use mesh_protocol::{
    ApprovalDecision, ApprovalRequest, DecisionActor, ErrorCode, ErrorPayload, Event,
    EventEnvelope, QuestionRequest,
};
use serde::Serialize;

use crate::BridgeEventDto;

use super::{MobileNotifier, NotifyKind, NotifyTarget};

fn tgt(
    hub: &str,
    sid: Option<&str>,
    kind: NotifyKind,
    turn: Option<&str>,
    req: Option<&str>,
) -> NotifyTarget {
    NotifyTarget {
        hub_id: hub.into(),
        session_id: sid.map(str::to_owned),
        kind,
        turn_id: turn.map(str::to_owned),
        request_id: req.map(str::to_owned),
    }
}

fn env(seq: u64, sid: Option<&str>, event: Event) -> EventEnvelope {
    EventEnvelope {
        seq,
        ts: seq as i64 * 1000,
        session_id: sid.map(str::to_owned),
        event,
    }
}

fn finish(turn_id: &str, ok: bool, detail: Option<&str>) -> Event {
    Event::TurnFinished {
        turn_id: turn_id.to_owned(),
        ok,
        interrupted: false,
        error: detail.map(|msg| ErrorPayload::new(ErrorCode::TurnFailed, msg)),
        duration_ms: 10,
        wait_ms: 0,
        model: None,
        provider: None,
        external_id: None,
        usage: None,
    }
}

fn approval(id: &str, sid: &str, tool: &str, detail: Option<&str>) -> Event {
    Event::ApprovalRequested {
        request: ApprovalRequest {
            id: id.to_owned(),
            session_id: sid.to_owned(),
            tool_name: tool.to_owned(),
            summary: "秘密命令 /Users/alice/.ssh/id_rsa".to_owned(),
            detail: detail.map(str::to_owned),
            awaiting_parent: false,
            created_at: 0,
            history: None,
        },
    }
}

fn question(id: &str, sid: &str, deferred: bool) -> Event {
    Event::QuestionRequested {
        request: QuestionRequest {
            id: id.to_owned(),
            session_id: sid.to_owned(),
            prompt: "私钥 token=secret-123".to_owned(),
            options: Vec::new(),
            items: Vec::new(),
            deferred,
            awaiting_parent: false,
            created_at: 0,
        },
    }
}

#[test]
fn live_notifications_carry_real_ids_lowercase_kind_and_no_sensitive_text() {
    let n = MobileNotifier::new();
    let cases = [
        (
            env(1, Some("s1"), finish("t1", true, None)),
            vec![
                ("hubId", "h1"),
                ("sessionId", "s1"),
                ("kind", "done"),
                ("turnId", "t1"),
            ],
        ),
        (
            env(
                2,
                Some("s1"),
                finish("t2", false, Some("读取 /private/secret_token 失败")),
            ),
            vec![
                ("hubId", "h1"),
                ("sessionId", "s1"),
                ("kind", "failed"),
                ("turnId", "t2"),
            ],
        ),
        (
            env(
                3,
                Some("s1"),
                approval("ap1", "s1", "Bash", Some("Bearer sk-secret")),
            ),
            vec![
                ("hubId", "h1"),
                ("sessionId", "s1"),
                ("kind", "approval"),
                ("requestId", "ap1"),
            ],
        ),
        (
            env(4, Some("s1"), question("q1", "s1", false)),
            vec![
                ("hubId", "h1"),
                ("sessionId", "s1"),
                ("kind", "question"),
                ("requestId", "q1"),
            ],
        ),
        (
            env(
                5,
                Some("c1"),
                Event::RequestEscalated {
                    request_id: "q2".into(),
                    is_question: true,
                },
            ),
            vec![
                ("hubId", "h1"),
                ("sessionId", "c1"),
                ("kind", "question"),
                ("requestId", "q2"),
            ],
        ),
    ];
    for (envelope, expected_extra) in cases {
        let out = n.process_envelope("h1", &envelope);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].target.as_ref().map(NotifyTarget::extra_entries),
            Some(expected_extra)
        );
    }
}

#[test]
fn unknown_session_empty_turn_and_multi_catchup_never_fabricate_ids() {
    let n = MobileNotifier::new();
    let unknown = n.process_envelope("h1", &env(1, None, finish("t-orphan", true, None)));
    assert_eq!(
        unknown[0].target,
        Some(tgt("h1", None, NotifyKind::Done, None, None))
    );

    let blank = n.process_envelope("h1", &env(2, Some("s1"), finish("   ", true, None)));
    assert_eq!(
        blank[0].target,
        Some(tgt("h1", Some("s1"), NotifyKind::Done, None, None))
    );

    n.on_connected("h1", 10);
    assert!(
        n.process_envelope("h1", &env(5, Some("s1"), question("q-only", "s1", true)))
            .is_empty()
    );
    let single = n.process_envelope("h1", &env(10, Some("s1"), Event::BgTasksChanged));
    assert_eq!(
        single[0].target,
        Some(tgt(
            "h1",
            Some("s1"),
            NotifyKind::Question,
            None,
            Some("q-only")
        ))
    );

    n.on_connected("h2", 20);
    assert!(
        n.process_envelope(
            "h2",
            &env(12, Some("s1"), approval("a1", "s1", "Bash", None))
        )
        .is_empty()
    );
    assert!(
        n.process_envelope("h2", &env(13, Some("s2"), question("q2", "s2", false)))
            .is_empty()
    );
    let multi = n.drain_catchups();
    assert_eq!(multi.len(), 1);
    assert_eq!(
        multi[0].target,
        Some(tgt("h2", None, NotifyKind::Approval, None, None))
    );
}

#[test]
fn click_resolution_trusts_only_sent_table_and_degrades_resolved_cross_host_and_cold_kill() {
    let n = MobileNotifier::new();
    assert!(n.take_pending_target().is_none()); // 进入前端就绪态验证实时分发

    let ap = n.process_envelope(
        "h1",
        &env(1, Some("s1"), approval("ap1", "s1", "Bash", None)),
    );
    let Some(ap_target) = ap[0].target.clone() else {
        assert!(ap[0].target.is_some());
        return;
    };
    let ap_id = n.register_sent_target(ap_target);
    assert!(ap_id.is_some());

    // 非 tap 动作一律忽略且不误消费已登记 ID，绝不自动批准或执行。
    assert!(n.resolve_click("dismiss", ap_id, |_| true).is_none());
    assert!(n.resolve_click("approve", ap_id, |_| true).is_none());

    // 审批已解决后点击：去掉 requestId 退化至该会话，且已消费 ID 不可重复注入。
    let resolved = Event::ApprovalResolved {
        approval_id: "ap1".into(),
        decision: ApprovalDecision::Allow,
        history_source_id: None,
        resolved_by: DecisionActor::Human,
    };
    assert!(
        n.process_envelope("h1", &env(2, Some("s1"), resolved))
            .is_empty()
    );
    assert_eq!(
        n.resolve_click("tap", ap_id, |hub| hub == "h1"),
        Some(tgt("h1", Some("s1"), NotifyKind::Approval, None, None))
    );
    assert!(n.resolve_click("tap", ap_id, |_| true).is_none());

    // 未知/伪造 ID 或冷杀重启后发送表为空：如实返回 None 退化回首页，不能引导到任意 Hub。
    assert!(n.resolve_click("tap", Some(99_999), |_| true).is_none());
    assert!(n.resolve_click("tap", None, |_| true).is_none());

    // 跨 Hub：仅按发送表真实 hubId 放行已配对 Hub；已移除 Hub 忽略。
    let cross = tgt("h2", Some("s9"), NotifyKind::Done, Some("t9"), None);
    let cross_ok_id = n.register_sent_target(cross.clone());
    assert_eq!(
        n.resolve_click("tap", cross_ok_id, |hub| hub == "h2"),
        Some(cross.clone())
    );
    let cross_removed_id = n.register_sent_target(cross);
    assert!(
        n.resolve_click("tap", cross_removed_id, |hub| hub == "h1")
            .is_none()
    );
}

#[test]
fn pending_and_live_dispatch_are_mutually_exclusive_and_emit_failure_never_stalls() {
    let n = MobileNotifier::new();

    // 1. 前端未就绪：点击仅写入 pending（不返回实时 emit），多次点击仅保留最新一条。
    let first_id =
        n.register_sent_target(tgt("h1", Some("s1"), NotifyKind::Done, Some("t1"), None));
    let second_id = n.register_sent_target(tgt(
        "h1",
        Some("s2"),
        NotifyKind::Question,
        None,
        Some("q9"),
    ));
    assert!(n.resolve_click("tap", first_id, |_| true).is_none());
    assert!(n.resolve_click("tap", second_id, |_| true).is_none());

    // 暂存期间提问被解决，认领时自动剥离 requestId，且消费一次即清空。
    let q_resolved = Event::QuestionResolved {
        question_id: "q9".into(),
        answer: "done".into(),
        resolved_by: DecisionActor::Human,
    };
    assert!(
        n.process_envelope("h1", &env(1, Some("s2"), q_resolved))
            .is_empty()
    );
    assert_eq!(
        n.take_pending_target(),
        Some(tgt("h1", Some("s2"), NotifyKind::Question, None, None))
    );
    assert!(n.take_pending_target().is_none());

    // 2. 前端已就绪：点击仅走实时返回，不写入 pending。
    let warm = tgt("h1", Some("s3"), NotifyKind::Done, Some("t3"), None);
    let warm_id = n.register_sent_target(warm.clone());
    assert_eq!(
        n.resolve_click("tap", warm_id, |_| true),
        Some(warm.clone())
    );
    assert!(n.take_pending_target().is_none());

    // 3. 实时 emit 失败回存兜底，但不卡住后续实时点击，且后续点击会覆盖旧兜底防止双重消费。
    n.stash_failed_emit(warm);
    let next = tgt("h1", Some("s4"), NotifyKind::Done, Some("t4"), None);
    let next_id = n.register_sent_target(next.clone());
    assert_eq!(n.resolve_click("tap", next_id, |_| true), Some(next));
    assert!(n.take_pending_target().is_none());

    // 4. WebView 重载回到未就绪态时，emit 失败回存可在重载后认领；移除 Hub 同步清空映射与暂存。
    let failed = tgt("h2", Some("s1"), NotifyKind::Done, Some("t1"), None);
    n.stash_failed_emit(failed.clone());
    n.mark_frontend_loading();
    assert_eq!(n.take_pending_target(), Some(failed.clone()));

    n.mark_frontend_loading();
    let h2_pending_id = n.register_sent_target(failed.clone());
    let h2_sent_id = n.register_sent_target(failed);
    assert!(n.resolve_click("tap", h2_pending_id, |_| true).is_none());
    n.clear_hub("h2");
    assert!(n.take_pending_target().is_none());
    assert!(n.resolve_click("tap", h2_sent_id, |_| true).is_none());
}

#[test]
fn target_validation_and_bridge_event_wire_signature_match_contract() {
    assert!(NotifyTarget::new(" ", Some("s1"), NotifyKind::Done, Some("t1"), None).is_none());
    assert!(NotifyTarget::new("h1\n", Some("s1"), NotifyKind::Done, Some("t1"), None).is_none());
    assert_eq!(
        NotifyTarget::new(
            "h1",
            Some("s1"),
            NotifyKind::Done,
            Some("t1"),
            Some("r-wrong")
        ),
        Some(tgt("h1", Some("s1"), NotifyKind::Done, Some("t1"), None))
    );

    let clicked = BridgeEventDto::NotificationClicked {
        target: tgt(
            "hub-1",
            Some("sess-1"),
            NotifyKind::Approval,
            None,
            Some("req-1"),
        ),
    };
    assert_eq!(
        to_wire(&clicked),
        Ok(r#"{"kind":"notification_clicked","target":{"hubId":"hub-1","sessionId":"sess-1","kind":"approval","requestId":"req-1"}}"#.into())
    );
    let Some(summary) = NotifyTarget::hub_summary("hub-2", NotifyKind::Approval) else {
        assert!(NotifyTarget::hub_summary("hub-2", NotifyKind::Approval).is_some());
        return;
    };
    assert_eq!(
        to_wire(&BridgeEventDto::NotificationClicked { target: summary }),
        Ok(
            r#"{"kind":"notification_clicked","target":{"hubId":"hub-2","kind":"approval"}}"#
                .into()
        )
    );
}

fn to_wire<T: Serialize>(value: &T) -> Result<String, MiniErr> {
    let mut out = String::new();
    value.serialize(MiniSer(&mut out))?;
    Ok(out)
}

#[derive(Debug, PartialEq, Eq)]
struct MiniErr(String);
impl std::fmt::Display for MiniErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for MiniErr {}
impl serde::ser::Error for MiniErr {
    fn custom<T: std::fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

struct MiniSer<'a>(&'a mut String);
struct MiniObj<'a>(&'a mut String, bool);

macro_rules! unused_ser {
    ($($f:ident($($a:ty),*) -> $r:ty;)*) => {
        $(fn $f(self, $(_: $a),*) -> Result<$r, MiniErr> { Err(MiniErr("unused".into())) })*
    };
}

impl<'a> serde::Serializer for MiniSer<'a> {
    type Ok = ();
    type Error = MiniErr;
    type SerializeSeq = serde::ser::Impossible<(), MiniErr>;
    type SerializeTuple = serde::ser::Impossible<(), MiniErr>;
    type SerializeTupleStruct = serde::ser::Impossible<(), MiniErr>;
    type SerializeTupleVariant = serde::ser::Impossible<(), MiniErr>;
    type SerializeMap = MiniObj<'a>;
    type SerializeStruct = MiniObj<'a>;
    type SerializeStructVariant = serde::ser::Impossible<(), MiniErr>;

    fn serialize_str(self, v: &str) -> Result<(), MiniErr> {
        self.0.push('"');
        self.0.push_str(v);
        self.0.push('"');
        Ok(())
    }
    fn serialize_none(self) -> Result<(), MiniErr> {
        self.0.push_str("null");
        Ok(())
    }
    fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<(), MiniErr> {
        v.serialize(self)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        v: &'static str,
    ) -> Result<(), MiniErr> {
        self.serialize_str(v)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, MiniErr> {
        self.0.push('{');
        Ok(MiniObj(self.0, true))
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeStruct, MiniErr> {
        self.0.push('{');
        Ok(MiniObj(self.0, true))
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: &T,
    ) -> Result<(), MiniErr> {
        Err(MiniErr("unused".into()))
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<(), MiniErr> {
        Err(MiniErr("unused".into()))
    }
    unused_ser! {
        serialize_bool(bool) -> (); serialize_i8(i8) -> (); serialize_i16(i16) -> ();
        serialize_i32(i32) -> (); serialize_i64(i64) -> (); serialize_u8(u8) -> ();
        serialize_u16(u16) -> (); serialize_u32(u32) -> (); serialize_u64(u64) -> ();
        serialize_f32(f32) -> (); serialize_f64(f64) -> (); serialize_char(char) -> ();
        serialize_bytes(&[u8]) -> (); serialize_unit() -> (); serialize_unit_struct(&'static str) -> ();
        serialize_seq(Option<usize>) -> Self::SerializeSeq; serialize_tuple(usize) -> Self::SerializeTuple;
        serialize_tuple_struct(&'static str, usize) -> Self::SerializeTupleStruct;
        serialize_tuple_variant(&'static str, u32, &'static str, usize) -> Self::SerializeTupleVariant;
        serialize_struct_variant(&'static str, u32, &'static str, usize) -> Self::SerializeStructVariant;
    }
}

impl serde::ser::SerializeMap for MiniObj<'_> {
    type Ok = ();
    type Error = MiniErr;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> Result<(), MiniErr> {
        if !self.1 {
            self.0.push(',');
        }
        self.1 = false;
        k.serialize(MiniSer(self.0))?;
        self.0.push(':');
        Ok(())
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), MiniErr> {
        v.serialize(MiniSer(self.0))
    }
    fn end(self) -> Result<(), MiniErr> {
        self.0.push('}');
        Ok(())
    }
}

impl serde::ser::SerializeStruct for MiniObj<'_> {
    type Ok = ();
    type Error = MiniErr;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        k: &'static str,
        v: &T,
    ) -> Result<(), MiniErr> {
        if !self.1 {
            self.0.push(',');
        }
        self.1 = false;
        self.0.push('"');
        self.0.push_str(k);
        self.0.push_str("\":");
        v.serialize(MiniSer(self.0))
    }
    fn end(self) -> Result<(), MiniErr> {
        self.0.push('}');
        Ok(())
    }
}
