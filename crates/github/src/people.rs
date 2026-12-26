//! People who sign in with GitHub. All that is asked is who they are.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{App, Refused, Result, Server, check, read, understand};

/// GitHub's own pages, where people sign in.
pub const WEB: &str = "https://github.com";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Person {
    /// This stays the same when they change their name, which someone else can
    /// then take.
    pub id: u64,
    pub login: String,
}

/// What it takes to sign people in, and who may. It has no `Debug`, so that it
/// can't end up in a log.
#[derive(Clone, Serialize, Deserialize)]
pub struct SignIn {
    pub client_id: String,
    pub client_secret: String,
    /// What we sign our own cookies with.
    pub signs_with: String,
    pub people: Vec<Person>,
    /// The numbers of those who may also change things. Nobody, if it was
    /// written before there was anything to press.
    #[serde(default)]
    pub operators: Vec<u64>,
}

impl SignIn {
    /// Where a browser goes to sign in. GitHub sends it to `back` afterwards,
    /// with `state` and a code.
    pub fn address(&self, web: &str, state: &str, back: &str) -> String {
        format!(
            "{web}/login/oauth/authorize?client_id={}&state={}&redirect_uri={}&allow_signup=false",
            encoded(&self.client_id),
            encoded(state),
            encoded(back)
        )
    }

    /// Who GitHub gave a code for. What it gives in exchange could do more
    /// than say that, so it goes no further than here.
    pub fn who(&self, web: &str, api: &str, code: &str, back: &str) -> Result<Person> {
        let given = self.exchange(web, code, back)?;
        // GitHub says that it's fine even when it isn't.
        let Some(token) = given["access_token"].as_str() else {
            let why = given["error"].as_str().unwrap_or("it gave no token");
            return Err(Refused::Final(format!("GitHub: {why}")));
        };
        understand(read(Server::new(api).get("/user", token)?)?)
    }

    /// Whether GitHub takes the client secret as this App's. Nobody has to sign
    /// in to find out: it says so before it looks at the code.
    pub fn is_right(&self, web: &str, back: &str) -> Result<bool> {
        let given = self.exchange(web, "none", back)?;
        match given["error"].as_str() {
            Some("incorrect_client_credentials") => Ok(false),
            Some("bad_verification_code") => Ok(true),
            other => {
                let why = other.unwrap_or("it didn't say what was wrong");
                Err(Refused::Final(format!("GitHub: {why}")))
            }
        }
    }

    fn exchange(&self, web: &str, code: &str, back: &str) -> Result<Value> {
        let ask = json!({
            "client_id": self.client_id, "client_secret": self.client_secret,
            "code": code, "redirect_uri": back,
        });
        let agent = links::agent(Some(Duration::from_secs(10)));
        let post = agent
            .post(format!("{web}/login/oauth/access_token"))
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .header("user-agent", "pipe");
        read(check(post.send(ask.to_string()))?.into_body())
    }
}

/// Whose name this is now.
pub fn person(api: &str, login: &str) -> Result<Person> {
    let mut bytes = login.bytes();
    if login.is_empty() || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(Refused::Final(format!("'{login}' isn't a name on GitHub")));
    }
    read(Server::new(api).get(&format!("/users/{login}"), "")?)
}

impl App {
    /// What it's called when someone signs in through it.
    pub fn client_id(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Itself {
            client_id: String,
        }
        let itself: Itself = read(self.server.get("/app", &self.proof()?)?)?;
        Ok(itself.client_id)
    }
}

/// Text that can go in an address as one value.
pub fn encoded(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) => out.push(b.into()),
            b => out += &format!("%{b:02X}"),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_has_only_what_it_was_given() {
        let sign_in = SignIn {
            client_id: "Iv1.a".into(),
            client_secret: "hidden".into(),
            signs_with: "hidden".into(),
            people: Vec::new(),
            operators: Vec::new(),
        };
        let to = sign_in.address(WEB, "a&b=c", "https://here/signed-in");
        assert_eq!(
            to,
            "https://github.com/login/oauth/authorize?client_id=Iv1.a&state=a%26b%3Dc\
             &redirect_uri=https%3A%2F%2Fhere%2Fsigned-in&allow_signup=false"
        );
    }
}
