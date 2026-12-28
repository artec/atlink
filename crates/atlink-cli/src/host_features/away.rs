use super::*;

#[derive(Serialize, Deserialize, Default)]
struct Policy {
    revision: u64,
    profile: Option<AwayProfile>,
    until: Option<u64>,
}
impl Policy {
    fn effective(&self, at: u64) -> AwayProfile {
        self.profile
            .filter(|_| self.until.is_some_and(|v| v > at))
            .unwrap_or(AwayProfile::Strict)
    }
    fn revision(&self, at: u64) -> String {
        format!(
            "v{}-{}",
            self.revision,
            u8::from(self.until.is_some_and(|v| at >= v))
        )
    }
    fn apply(&mut self, c: &AwayChange, at: u64) -> Reply<()> {
        if !c.valid() {
            return Err((400, "invalid_away"));
        }
        if c.revision != self.revision(at) {
            return Err(STALE);
        }
        self.revision = self.revision.checked_add(1).ok_or(BUSY)?;
        self.profile = Some(c.profile);
        self.until = (c.minutes > 0).then(|| at + u64::from(c.minutes) * 60000);
        Ok(())
    }
}
impl Host {
    pub(super) fn restricted(&self, g: &ProjectGrant) -> bool {
        g.access_mode != "ask"
            || self
                .scope(Some(g))
                .and_then(|dir| load::<Policy>(&dir.join("away.json")))
                .map_or(true, |p| p.effective(now()) != AwayProfile::Strict)
    }
    pub(super) fn handle_away(&self, a: &ScheduleAuthority, m: &str, p: Value) -> Reply {
        let invalid = (400, "invalid_away");
        let (id, change) = match m {
            AWAY_GET => {
                let query: AwayQuery = serde_json::from_value(p).map_err(|_| invalid)?;
                let Some(id) = query.project_id else {
                    return Ok(json!({"projects":self.projects(|_|true)}));
                };
                (id, None)
            }
            AWAY_SET => {
                let change: AwayChange = serde_json::from_value(p).map_err(|_| invalid)?;
                (change.project_id.clone(), Some(change))
            }
            _ => return Err(invalid),
        };
        let g = self.project(&id).map_err(|_| (403, "away_denied"))?;
        let path = self.scope(Some(&g))?.join("away.json");
        let mut state: Policy = load(&path)?;
        let at = now();
        if let Some(c) = change {
            state.apply(&c, at)?;
            if !a.live() || self.project(&id)? != g {
                return Err(DENIED);
            }
            save(&path, &state)?;
        }
        Ok(
            json!({"projectId":id,"profile":state.effective(at),"revision":state.revision(at),
            "expiresAtMs":state.until.filter(|u|*u>at),"nowMs":at}),
        )
    }
}

#[test]
fn expires_and_rejects_stale_changes() {
    for profile in [
        AwayProfile::ReadOnly,
        AwayProfile::Reports,
        AwayProfile::Strict,
    ] {
        let mut p = Policy::default();
        let c = AwayChange {
            project_id: "p".into(),
            revision: p.revision(0),
            profile,
            minutes: if profile == AwayProfile::Strict {
                0
            } else {
                15
            },
        };
        p.apply(&c, 0).unwrap();
        assert_eq!(p.effective(1), profile);
        assert_eq!(p.apply(&c, 2), Err(STALE));
        assert_eq!(p.effective(900000), AwayProfile::Strict);
    }
}
