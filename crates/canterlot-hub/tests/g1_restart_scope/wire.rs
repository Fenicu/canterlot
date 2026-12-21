include!("wire_common.rs");

pub const PILOT: &[&str] = &["exec_v1", "pilot_v1"];

impl Peer {
    pub async fn pulse(&mut self, at: u64) {
        let seq = self.send_heartbeat(at).await;
        self.until(
            "heartbeat",
            |m| matches!(m, Down::HeartbeatAck(a) if a.seq == seq),
        )
        .await;
    }

    pub async fn snapshot(&mut self, provider: &str, account: &str, used: u32) {
        self.until("committed snapshot", |m| {
            matches!(m, Down::LimitsSnapshot(s)
            if s.provider == provider && s.account == account
            && s.current.iter().any(|w| w.used_permille == used))
        })
        .await;
    }
}
