use std::time::Duration;

use fantasma_auth::{Mail, Mailer, SmtpMailer};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use url::Url;

/// Accepts one SMTP session, answers every command with success, and returns the transcript up to the message's end.
async fn relay(listener: TcpListener) -> String {
    let (socket, _) = listener.accept().await.expect("connection");
    let (read, mut write) = socket.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut transcript = String::new();
    write.write_all(b"220 fake ESMTP\r\n").await.expect("greet");
    let mut in_data = false;
    while let Some(line) = lines.next_line().await.expect("line") {
        transcript.push_str(&line);
        transcript.push('\n');
        let reply: &[u8] = if in_data {
            if line != "." {
                continue;
            }
            write.write_all(b"250 queued\r\n").await.expect("reply");
            break;
        } else if line.starts_with("EHLO") {
            b"250 fake\r\n"
        } else if line == "DATA" {
            in_data = true;
            b"354 go ahead\r\n"
        } else {
            b"250 ok\r\n"
        };
        write.write_all(reply).await.expect("reply");
    }
    transcript
}

#[tokio::test]
async fn delivers_through_an_smtp_relay() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let port = listener.local_addr().expect("address").port();
    let relay = tokio::spawn(relay(listener));

    let mailer = SmtpMailer::new(
        &format!("smtp://127.0.0.1:{port}"),
        "Fantasma <noreply@fantasma.example>",
    )
    .expect("mailer");
    let link = Url::parse("https://fantasma.example/auth/email/verify?token=abc").expect("url");
    let to = "mario@example.it".parse().expect("email");
    mailer
        .send(Mail::magic_link(to, &link, Duration::from_mins(15)))
        .await
        .expect("sent");
    let transcript = tokio::time::timeout(Duration::from_secs(5), relay)
        .await
        .expect("relay finished")
        .expect("relay task");
    assert!(
        transcript.contains("MAIL FROM:<noreply@fantasma.example>"),
        "{transcript}"
    );
    assert!(
        transcript.contains("RCPT TO:<mario@example.it>"),
        "{transcript}"
    );
    assert!(
        transcript.contains("Subject: Sign in to Fantasma"),
        "{transcript}"
    );
    assert!(
        transcript.contains("Content-Transfer-Encoding: quoted-printable"),
        "{transcript}"
    );
    assert!(transcript.contains("verify?token=3Dabc"), "{transcript}");
}

#[tokio::test]
async fn reports_an_unreachable_relay() {
    let mailer = SmtpMailer::new("smtp://127.0.0.1:1", "noreply@fantasma.example").expect("mailer");
    let to = "mario@example.it".parse().expect("email");
    let link = Url::parse("https://fantasma.example").expect("url");
    let error = mailer
        .send(Mail::magic_link(to, &link, Duration::from_mins(15)))
        .await
        .expect_err("nobody listens on port 1");
    assert!(
        error.to_string().starts_with("sending mail failed"),
        "{error}"
    );
}
