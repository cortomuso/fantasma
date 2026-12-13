mod email;
mod mail;
mod token;

pub use email::{Email, InvalidEmail};
pub use mail::{Mail, MailError, Mailer, Sending, SmtpMailer, Unconfigured};
pub use token::Token;
