//! HTML that text can't get into as anything but text.

use std::fmt::{self, Display, Formatter};

/// Made only by `html!`, so whatever else is in it was made safe.
#[derive(Clone, Default)]
pub struct Html(pub(super) String);

impl Display for Html {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Something to put in HTML.
pub trait Put {
    fn put(&self) -> String;
}

impl Put for Html {
    fn put(&self) -> String {
        self.0.clone()
    }
}

impl Put for str {
    fn put(&self) -> String {
        let mut out = String::with_capacity(self.len());
        for c in self.chars() {
            match c {
                '&' => out += "&amp;",
                '<' => out += "&lt;",
                '>' => out += "&gt;",
                '"' => out += "&quot;",
                '\'' => out += "&#39;",
                c => out.push(c),
            }
        }
        out
    }
}

impl Put for String {
    fn put(&self) -> String {
        self.as_str().put()
    }
}

impl Put for u64 {
    fn put(&self) -> String {
        self.to_string()
    }
}

impl<T: Put + ?Sized> Put for &T {
    fn put(&self) -> String {
        (*self).put()
    }
}

impl<T: Put> Put for Option<T> {
    fn put(&self) -> String {
        self.as_ref().map(Put::put).unwrap_or_default()
    }
}

impl<T: Put> Put for Vec<T> {
    fn put(&self) -> String {
        self.iter().map(Put::put).collect()
    }
}

/// Like `format!`, but each value is made safe unless it's HTML already. Values
/// come after the text: naming one inside it would go round that.
macro_rules! html {
    ($text:literal $(, $value:expr)* $(,)?) => {
        $crate::web::html::Html(format!($text $(, $crate::web::html::Put::put(&$value))*))
    };
}
pub(crate) use html;

#[cfg(test)]
mod tests {
    #[test]
    fn text_stays_text() {
        let bad = r#"<img src=x onerror="a()">&'"#;
        let inner = html!("<b title=\"{}\">{}</b>", bad, Some(bad));
        let safe = "&lt;img src=x onerror=&quot;a()&quot;&gt;&amp;&#39;";
        let expect = format!("<b title=\"{safe}\">{safe}</b>");
        assert_eq!(inner.to_string(), expect);
        // Once is enough.
        let both = vec![inner.clone(), inner];
        assert_eq!(html!("{}", both).to_string(), expect.repeat(2));
    }
}
