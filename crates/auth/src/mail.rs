use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use lettre::message::Mailbox;
use lettre::message::header::ContentType;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use url::Url;

use crate::Email;

/// A plain-text message to one recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    pub to: Email,
    pub subject: String,
    pub body: String,
}

impl Mail {
    #[must_use]
    pub fn magic_link(to: Email, link: &Url, ttl: Duration) -> Self {
        let minutes = ttl.as_secs() / 60;
        Self {
            to,
            subject: "Sign in to Fantasma".into(),
            body: format!(
                "Open this link to sign in to Fantasma:\n\n{link}\n\n\
                 It works once and expires in {minutes} minutes. \
                 If you did not ask to sign in, ignore this email.\n"
            ),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("sending mail failed: {0}")]
pub struct MailError(Box<dyn std::error::Error + Send + Sync>);

pub type Sending<'a> = Pin<Box<dyn Future<Output = Result<(), MailError>> + Send + 'a>>;

pub trait Mailer: fmt::Debug + Send + Sync {
    fn send(&self, mail: Mail) -> Sending<'_>;
}

/// Delivery through an SMTP relay.
#[derive(Debug, Clone)]
pub struct SmtpMailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

impl SmtpMailer {
    /// `url` is `smtps://user:pass@host` for implicit TLS, `smtp://host?tls=required` for STARTTLS,
    /// or `smtp://host` in plain text for a local catcher. `from` is a mailbox like `Fantasma <noreply@example.com>`.
    pub fn new(url: &str, from: &str) -> Result<Self, MailError> {
        let transport = AsyncSmtpTransport::<Tokio1Executor>::from_url(url)
            .map_err(|error| MailError(error.into()))?
            .build();
        let from = from
            .parse()
            .map_err(|error: lettre::address::AddressError| MailError(error.into()))?;
        Ok(Self { transport, from })
    }
}

impl Mailer for SmtpMailer {
    fn send(&self, mail: Mail) -> Sending<'_> {
        Box::pin(async move {
            let to = mail
                .to
                .as_str()
                .parse()
                .map_err(|error: lettre::address::AddressError| MailError(error.into()))?;
            let message = Message::builder()
                .from(self.from.clone())
                .to(Mailbox::new(None, to))
                .subject(mail.subject)
                .header(ContentType::TEXT_PLAIN)
                .body(mail.body)
                .map_err(|error| MailError(error.into()))?;
            self.transport
                .send(message)
                .await
                .map_err(|error| MailError(error.into()))?;
            Ok(())
        })
    }
}

/// Stands in when no relay is configured: every send fails, so sign-in reports itself unavailable.
#[derive(Debug, Clone, Copy, Default)]
pub struct Unconfigured;

impl Mailer for Unconfigured {
    fn send(&self, _: Mail) -> Sending<'_> {
        Box::pin(async { Err(MailError("no SMTP relay is configured".into())) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn email() -> Email {
        "mario@example.it".parse().expect("valid")
    }

    #[test]
    fn magic_link_mail_carries_the_link_and_its_lifetime() {
        let link = Url::parse("https://fantasma.example/auth/email/verify?token=abc").expect("url");
        let mail = Mail::magic_link(email(), &link, Duration::from_mins(15));
        assert_eq!(mail.to, email());
        assert!(mail.body.contains(link.as_str()), "{}", mail.body);
        assert!(mail.body.contains("15 minutes"), "{}", mail.body);
    }

    #[tokio::test]
    async fn unconfigured_delivery_fails() {
        let mail = Mail::magic_link(
            email(),
            &Url::parse("https://x.example").expect("url"),
            Duration::ZERO,
        );
        let error = Unconfigured.send(mail).await.expect_err("fails");
        assert!(error.to_string().contains("no SMTP relay"), "{error}");
    }

    #[test]
    fn rejects_bad_relay_settings() {
        assert!(SmtpMailer::new("http://nope", "Fantasma <noreply@example.it>").is_err());
        assert!(SmtpMailer::new("smtp://localhost", "not a mailbox").is_err());
    }
}
