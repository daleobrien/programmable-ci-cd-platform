//! Talking to the control plane.

use std::time::Duration;

use links::{Refused, again, agent, check};
use serde_json::Value;
use ureq::Agent;

#[derive(Clone)]
pub struct Api {
    url: String,
    token: String,
    agent: Agent,
}

impl Api {
    pub fn new(url: &str, pass: &str) -> Self {
        Self {
            url: url.trim_end_matches('/').into(),
            token: format!("Bearer {pass}"),
            agent: agent(Some(Duration::from_secs(40))),
        }
    }

    pub fn try_post(&self, what: &str, body: &Value) -> Result<Value, Refused> {
        let post = self.agent.post(format!("{}/worker/{what}", self.url));
        let post = post.header("authorization", &self.token);
        // Without this, API Gateway takes it for something that isn't text.
        let post = post.header("content-type", "application/json");
        let mut answer = check(post.send(body.to_string()))?;
        // A pipeline can be longer than the usual limit for an answer.
        let read = answer.body_mut().with_config().limit(64 << 20);
        let text = read.read_to_string();
        let text = text.map_err(|e| Refused::ForNow(e.to_string()))?;
        serde_json::from_str(&text).map_err(|e| Refused::Final(e.to_string()))
    }

    pub fn post(&self, what: &str, body: &Value) -> Result<Value, String> {
        again(|| self.try_post(what, body)).map_err(|why| format!("{what}: {why}"))
    }
}

/// AWS is about to take this machine back.
pub const GOING: &str = "spot/instance-action";
/// It is likelier to than it was.
pub const AT_RISK: &str = "events/recommendations/rebalance";

/// Whether AWS has given this machine a notice. If there's no telling, no.
pub fn has_notice(metadata: &str, notice: &str) -> bool {
    let agent = agent(Some(Duration::from_secs(2)));
    let token = agent.put(format!("{metadata}/latest/api/token"));
    let token = token.header("x-aws-ec2-metadata-token-ttl-seconds", "60");
    let Ok(mut token) = check(token.send_empty()) else {
        return false;
    };
    let Ok(token) = token.body_mut().read_to_string() else {
        return false;
    };
    let notice = agent.get(format!("{metadata}/latest/meta-data/{notice}"));
    // It isn't found until there is one.
    check(notice.header("x-aws-ec2-metadata-token", token).call()).is_ok()
}
