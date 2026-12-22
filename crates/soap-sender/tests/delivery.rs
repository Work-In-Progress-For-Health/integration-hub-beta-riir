//! Against a real HTTP endpoint.
//!
//! Implements `spec/10-senders.md` §6.8.
//!
//! The spec names `wiremock`; this uses a few lines of `tokio` instead. The
//! rows being covered are "answer this status with this body", which does
//! not need a mocking framework, and adding one would put a dependency in
//! the build for something a `TcpListener` already does.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ihb_sender::{Delivery, DeliveryError};
use soap_sender::{Endpoint, SoapClient};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const MESSAGE: &str = "MSH|^~\\&|252|252|100|100|20250505232332||ADT^A31^ADT_A05|MSGID1|P|2.5";

/// How the endpoint answers one request.
#[derive(Clone)]
enum Answer {
    /// A status and a body.
    Respond(u16, String),
    /// Read the request and never answer.
    Silence,
}

/// A running endpoint.
struct Server {
    url: String,
    /// Every request head it received, in order.
    heads: Arc<std::sync::Mutex<Vec<String>>>,
    /// Every request body it received, in order.
    received: Arc<std::sync::Mutex<Vec<String>>>,
    /// How many requests it has seen.
    requests: Arc<AtomicUsize>,
    _task: tokio::task::JoinHandle<()>,
}

/// Start an endpoint that answers each request from a script, in order.
async fn endpoint(script: Vec<Answer>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let heads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let received = Arc::new(std::sync::Mutex::new(Vec::new()));
    let requests = Arc::new(AtomicUsize::new(0));

    let recorded_heads = Arc::clone(&heads);
    let bodies = Arc::clone(&received);
    let counter = Arc::clone(&requests);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let script = script.clone();
            let recorded_heads = Arc::clone(&recorded_heads);
            let bodies = Arc::clone(&bodies);
            let counter = Arc::clone(&counter);

            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = vec![0_u8; 8192];

                // Read until the body is complete enough to answer.
                loop {
                    let Ok(read) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);

                    let text = String::from_utf8_lossy(&buffer).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let declared: usize = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    if body.len() < declared {
                        continue;
                    }

                    recorded_heads.lock().unwrap().push(head.to_string());
                    bodies.lock().unwrap().push(body.to_string());
                    let index = counter.fetch_add(1, Ordering::SeqCst);

                    match script.get(index).cloned() {
                        Some(Answer::Silence) | None if script.is_empty() => return,
                        Some(Answer::Silence) => {
                            tokio::time::sleep(Duration::from_secs(3600)).await;
                            return;
                        }
                        Some(Answer::Respond(status, response)) => {
                            let head = format!(
                                "HTTP/1.1 {status} X\r\nContent-Type: text/xml\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                                response.len()
                            );
                            let _ = stream.write_all(head.as_bytes()).await;
                            let _ = stream.write_all(response.as_bytes()).await;
                            let _ = stream.flush().await;
                            return;
                        }
                        None => return,
                    }
                }
            });
        }
    });

    Server {
        url: format!("http://{address}/soap"),
        heads,
        received,
        requests,
        _task: task,
    }
}

/// A client pointed at `server`.
fn client(server: &Server, timeout: Duration) -> SoapClient {
    SoapClient::new(Endpoint {
        url: server.url.clone(),
        timeout,
        api_key: None,
        client_cert_path: None,
    })
}

/// Answer once with `status` and `body`.
async fn answering(status: u16, body: &str) -> Server {
    endpoint(vec![Answer::Respond(status, body.to_string())]).await
}

#[tokio::test]
async fn a_status_element_saying_yes_is_accepted() {
    // spec/10-senders.md §4.4's third row, and §6.8.
    for code in ["AA", "CA"] {
        let server = answering(
            200,
            &format!("<Envelope><Status>{code}</Status></Envelope>"),
        )
        .await;
        let mut client = client(&server, Duration::from_secs(5));

        assert!(
            client.deliver(MESSAGE).await.unwrap().is_accepted(),
            "{code}"
        );
    }
}

#[tokio::test]
async fn a_status_element_saying_anything_else_is_rejected() {
    // §4.4's fourth row.
    for code in ["AE", "AR", "XX"] {
        let server = answering(
            200,
            &format!("<Envelope><Status>{code}</Status></Envelope>"),
        )
        .await;
        let mut client = client(&server, Duration::from_secs(5));

        let verdict = client.deliver(MESSAGE).await.unwrap();
        assert!(!verdict.is_accepted(), "{code}");
    }
}

#[tokio::test]
async fn a_fault_is_rejected_whatever_the_status() {
    // §4.4's second row, and §4.4.1 — the reason it is checked before
    // parsing. Without it a fault with no `Status` element reads as
    // success.
    let fault = "<soapenv:Envelope><soapenv:Body><soapenv:Fault>\
                 <faultcode>Server</faultcode></soapenv:Fault></soapenv:Body></soapenv:Envelope>";

    for status in [200, 202, 500] {
        let server = answering(status, fault).await;
        let mut client = client(&server, Duration::from_secs(5));

        assert!(
            !client.deliver(MESSAGE).await.unwrap().is_accepted(),
            "{status}"
        );
    }
}

#[tokio::test]
async fn a_non_ok_status_is_rejected() {
    // §4.4's first row.
    for status in [400, 401, 404, 500, 503] {
        let server = answering(status, "<Status>AA</Status>").await;
        let mut client = client(&server, Duration::from_secs(5));

        assert!(
            !client.deliver(MESSAGE).await.unwrap().is_accepted(),
            "{status}"
        );
    }
}

#[tokio::test]
async fn a_minimal_empty_response_is_accepted() {
    // §4.4's last row and §4.4.1 — deliberate: some endpoints answer a bare
    // 200. The fault check above is what stops this swallowing a failure.
    for status in [200, 202] {
        let server = answering(status, "").await;
        let mut client = client(&server, Duration::from_secs(5));

        assert!(
            client.deliver(MESSAGE).await.unwrap().is_accepted(),
            "{status}"
        );
    }
}

#[tokio::test]
async fn a_page_that_is_not_soap_is_not_a_delivery() {
    // §4.4.1b — a gateway's sign-in page answers 200 like anything else.
    for body in ["<html><body>Sign in</body></html>", "OK"] {
        let server = answering(200, body).await;
        let mut client = client(&server, Duration::from_secs(5));

        let verdict = client.deliver(MESSAGE).await.unwrap();
        assert!(!verdict.is_accepted(), "{body}: {verdict:?}");
    }
}

#[tokio::test]
async fn the_envelope_that_goes_out_is_the_specified_one() {
    // §4.2 and §6.5 — asserted on what the endpoint actually received,
    // rather than on the wrapper in isolation.
    let server = answering(200, "<Status>AA</Status>").await;
    let mut client = client(&server, Duration::from_secs(5));

    client.deliver("PID|||1||O'BRIEN^\"J\"&<x>").await.unwrap();

    let head = server.heads.lock().unwrap()[0].clone();
    assert!(
        head.starts_with("POST /soap HTTP/1.1\r\n"),
        "expected origin-form request line: {head:?}"
    );
    let authority = server
        .url
        .strip_prefix("http://")
        .unwrap()
        .strip_suffix("/soap")
        .unwrap();
    assert!(
        head.lines()
            .any(|line| line.eq_ignore_ascii_case(&format!("host: {authority}"))),
        "expected Host: {authority} in {head:?}"
    );

    let body = server.received.lock().unwrap()[0].clone();

    assert!(body.contains("<soapenv:Envelope"), "{body}");
    assert!(body.contains("<SendHL7Message>"), "{body}");
    assert!(body.contains("&amp;"), "the ampersand is escaped: {body}");
    assert!(body.contains("&lt;x&gt;"), "the angle brackets are: {body}");
    assert!(body.contains("O'BRIEN"), "the apostrophe is not: {body}");
    assert!(body.contains("\"J\""), "nor the quotes: {body}");
}

#[tokio::test]
async fn a_timeout_retries_exactly_once_then_fails() {
    // §4.3 — the wording is normative, and the retry count is the point.
    let server = endpoint(vec![Answer::Silence, Answer::Silence]).await;
    let mut client = client(&server, Duration::from_secs(1));

    let error = client.deliver(MESSAGE).await.unwrap_err();

    assert_eq!(
        error,
        DeliveryError::Connection("No SOAP response within 1 seconds".to_string())
    );
    assert_eq!(
        server.requests.load(Ordering::SeqCst),
        2,
        "the first attempt and exactly one retry"
    );
}

#[tokio::test]
async fn the_retry_succeeds_when_the_endpoint_answers_the_second_time() {
    // §4.3 — the case the retry exists for.
    let server = endpoint(vec![
        Answer::Silence,
        Answer::Respond(200, "<Status>AA</Status>".to_string()),
    ])
    .await;
    let mut client = client(&server, Duration::from_secs(1));

    assert!(client.deliver(MESSAGE).await.unwrap().is_accepted());
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_endpoint_that_is_not_there_fails_without_retrying() {
    // §4.3 — a connection error fails immediately. The endpoint is not
    // there; trying again in the same millisecond will not change that, and
    // Service Bus redelivers with backoff.
    let mut client = SoapClient::new(Endpoint {
        url: "http://127.0.0.1:1/soap".to_string(),
        timeout: Duration::from_millis(200),
        api_key: None,
        client_cert_path: None,
    });

    let error = client.deliver(MESSAGE).await.unwrap_err();

    assert!(
        error.to_string().starts_with("SOAP connection error:"),
        "§4.3's exact wording: {error}"
    );
    assert_eq!(
        error.validation_result(),
        "Message sending failed - connection/timeout error"
    );
}

#[tokio::test]
async fn the_wis_format_posts_the_wis_envelope() {
    // spec/10-senders.md §4.6.2, over a real socket, and §4.4 unchanged.
    let server = answering(200, "<Envelope><Status>AA</Status></Envelope>").await;
    let mut sender = client(&server, Duration::from_secs(5)).with_format(soap_sender::Format::Wis);

    let verdict = sender.deliver(MESSAGE).await.unwrap();

    assert!(verdict.is_accepted());
    let posted = server.received.lock().unwrap()[0].clone();
    assert!(posted.contains("CaptureFromFiorona"), "{posted}");
    assert!(!posted.contains("SendHL7Message"), "{posted}");
}

#[tokio::test]
async fn an_unconvertible_message_is_not_posted_under_the_wis_format() {
    // spec/10-senders.md §4.6.3 — an `Unexpected` failure, and no request.
    let server = answering(200, "").await;
    let mut sender = client(&server, Duration::from_secs(5)).with_format(soap_sender::Format::Wis);

    let error = sender.deliver("not HL7 at all").await.unwrap_err();

    assert!(matches!(error, DeliveryError::Unexpected(_)), "{error:?}");
    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
}

const TEST_CA_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----\n\
MIIC6DCCAdCgAwIBAgIUdBVsJO6e+T188i+QorYn3LKzVLEwDQYJKoZIhvcNAQEL\n\
BQAwFDESMBAGA1UEAwwJSUhCVGVzdENBMB4XDTI2MTIwNzE5MDIzMFoXDTM2MTIw\n\
NDE5MDIzMFowFDESMBAGA1UEAwwJSUhCVGVzdENBMIIBIjANBgkqhkiG9w0BAQEF\n\
AAOCAQ8AMIIBCgKCAQEAs2dKQkoob1Yxqe4pltb8/bvkG4HM6VQgzQ29+KfhNSGp\n\
aJgjl90WbIpRybUHyZ+czIT6RVxq0kyGRmUw0sUhEZ9/LWZd9vS9/fcsMwZjjWS7\n\
Z9D11inNUGWIhvsmVy3TGAKIrZkf3gPwMF3a5A909w4fQWqK4HncWCku0qX1VHjq\n\
WLC7zxAK2jM4gLwVPobVUZtHnm+yiYy3s+ye9g4mH29Ijv9GlmTmvH15BVDHy2vl\n\
C+3K3Wh1OjsMwtiqIGZJdOo0yi1qi7nJwbHsriSlNrhH75OU1KQuJMFxZImb3xNv\n\
HLfXeEyTDL1jwoK0a4GGSlFOyaH1FK1EXMwA2t4hNQIDAQABozIwMDAdBgNVHQ4E\n\
FgQUcdfzcQ4YqKcVkPYaYIP3+18H+NswDwYDVR0TAQH/BAUwAwEB/zANBgkqhkiG\n\
9w0BAQsFAAOCAQEANms+cw39xVFGjoGgcXneMSk+L4vsYU6bB+bUOHvG8izddjL+\n\
I90L5wK/M8AA6tRnhS4wkjBs9RtIOzfhRhAysCS9FEJU70NqaO2HGZceJjlCguxj\n\
8ZMJXT0b7cmVXs+uK7GoTTO4p1S9kceoXBtMIj3fpA2HiITbrzCtinePZH5oTp9H\n\
g9TL/OfYWeIH29ULAFxfC0bVbQHBfjEzWrjUyQcbhr1V3XSPWe1c7wUvb8MJNOrr\n\
cG6ou0NDad2ZckiUJWgRIbamO+KnrTvEsarKmNiyUNnI4ZFSSj4Yn747SUiXeTRC\n\
IQ28864evvZ8xRIP/atqNJV6hyY45YiBrfLBIw==\n\
-----END CERTIFICATE-----";

const TEST_SRV_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----\n\
MIIC1DCCAbygAwIBAgIUFXHEGbLfSra/ygCv/CPlh4lb5aYwDQYJKoZIhvcNAQEL\n\
BQAwFDESMBAGA1UEAwwJSUhCVGVzdENBMB4XDTI2MTIwNzE5MDIzMFoXDTM2MTIw\n\
NDE5MDIzMFowFDESMBAGA1UEAwwJbG9jYWxob3N0MIIBIjANBgkqhkiG9w0BAQEF\n\
AAOCAQ8AMIIBCgKCAQEApbyNKo7H1jJ6NgbIGz/LNjgfrEqQshwf3tG8Vnnwt6Eb\n\
ADsoo2oLwArv/7CtI9JKYwcpL9Ix3yq8owLJbDE8ENULGDQU3qT/gmsXVc7Eg9rr\n\
VFh5TimxduEvtUdh2kJWRbF5mBZPFhC7MQIYabRrYGdfX75/wqzepRjeaTiWRt8C\n\
KEa5hAQWhecKnSCzzkjxRPn7uG2sJ42USfmVBvJqqhH7n7P5ejJF35l9nhZeriuI\n\
fHOAWo8cUw1UNMs3cVapBX4EYrO3h32IBCE7StY0XY8ZrJq+eIsl+GzO+OQ4NuOd\n\
RP5h4u4LeUMHqW4LJGzRws47j7Hvq3YloOuzWttM5QIDAQABox4wHDAaBgNVHREE\n\
EzARgglsb2NhbGhvc3SHBH8AAAEwDQYJKoZIhvcNAQELBQADggEBAKAykI3ZLeXH\n\
UjUJxCbT65eTJqIWB6IVwO2SHNFjv0uIhhjyN4OkbB1IASMxtrzWoLSuF8EI3wZ2\n\
7nk69FO60EQnb2z/BaD1fL8Cz9+JUMUzges2U2JCXk1IBjpfk/YlTfc0m2mTBrXB\n\
kwkc0JLqgci7zpPoQ0u9ZwIVNdkGurt7gG+UYzyGbi/E/BO9D26bzO5lLbP/7Ufa\n\
8MMvx4AjfceKp9/mcyCVp3Nw4i32KDIF4m8UZmPrm4rZXy+waeJsu2gDGpmmHELN\n\
jKzMdUrZwdSy3TBMO9ZwnGx9sEGifs02q5WHiX9ahVtB0zpAqpKBZH33ppCavSby\n\
f4fG17+XCQY=\n\
-----END CERTIFICATE-----";

const TEST_SRV_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\n\
MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQClvI0qjsfWMno2\n\
BsgbP8s2OB+sSpCyHB/e0bxWefC3oRsAOyijagvACu//sK0j0kpjBykv0jHfKryj\n\
AslsMTwQ1QsYNBTepP+CaxdVzsSD2utUWHlOKbF24S+1R2HaQlZFsXmYFk8WELsx\n\
AhhptGtgZ19fvn/CrN6lGN5pOJZG3wIoRrmEBBaF5wqdILPOSPFE+fu4bawnjZRJ\n\
+ZUG8mqqEfufs/l6MkXfmX2eFl6uK4h8c4BajxxTDVQ0yzdxVqkFfgRis7eHfYgE\n\
ITtK1jRdjxmsmr54iyX4bM745Dg2451E/mHi7gt5QwepbgskbNHCzjuPse+rdiWg\n\
67Na20zlAgMBAAECggEAJbRjEyr/aIn8Rp09WgGl2/RhtEMUbwi58WmapLvCGSyE\n\
JYXP5XljKfHzDqLliNA3DxdadeAma2RgHN+t7ji3NwcYqo1ysAIuhL+TQ/ixuWON\n\
BRfJpRAUKPzq6x1NtCdCVEGfbYupu1XcGDanUijzArARwQjoLORCFKI3Ow3eFkoY\n\
8nDGkb+5sTF4weLldUSGsbwKsjMlYTu3ekMOyd3Ma7qQcYyU0u40pLCapgQBXa3O\n\
meUbt2svk8CnEbLD778ZZMXRxKvD4t0M/5QKpIsdLMBYofzRKbfGpFs1FECuhU6S\n\
Xbbm6TZkRA8DNykyUrUoFPoLUhXQS52idZ27D9GNYQKBgQDX8CUM3R0dO/bLDIxB\n\
5i83IsfhV8qWW7NVxCHF1ZorH++IfAslOJE6hFghzYdy8xqyfHEZoEWpqKLlf8eU\n\
uqF7Cj2vUnlnbO0sfjYZv1tFGFP9PF2F9JT9fv76QZHcht6AE4q/flMwoZAL6HbI\n\
MUyn1/zz+zIkbG/kG6aCRAD20QKBgQDEfB0FZ5Tz1H/pp+LHQddUkSeLZYZS1rGi\n\
CI9Ba1GQZNUadidQ51a4vCbDwunzdEUSV2k3AtU7J8E0lpvHajjhtp48WNK04eUA\n\
LNR0M3YHXwdjPivpGjg0tuaxiPC7YKyzjotTwFCNCVEBVMTbxndVCb9f3696ULyc\n\
hMcU660h1QKBgE158jEtXHbSvveXZvN1/VbQ+dpWP2+3Mx8AogVzYD881BqqNu2B\n\
4EmYlm56abDKnLeRgprpMFVxFhE1yYwJckrNH9i5xKlhIa+nEQ4n5D1kPy5K7FtV\n\
p+dUG3P69rSjB034tP2D+6ElNqOvIn8tgQ1vp2h6pkD/Tx4O9a0jbR0hAoGAB6Xp\n\
H0e75Y3U+MxfKHBoqFMKHgPyqZDP00XQBbTetOcn4GLO/vgySPiR7bbNkntpIOCk\n\
KM8Ea8wNWjWulKGO20JXgHPYp8/PMSWNk4RZSMorKHLIFMe/flXMPwbcj/6gWlDn\n\
HXhz6jl9nLam/wMHrBi4CUxUsUcpQFJuyWKvF40CgYBWvJ4+6vEtsH1Xs666qH6l\n\
wQcAAv57jg9nzLGw4i5aweFybehQTOkAHF6+55Bjt9cPii+PlxYxB6Z5l/O2d8Dl\n\
cstRhQxwP1Q2oQp1W8wY+P8NqwOSaqw46Lb38zvUkpyOz+QcTIE5icMAwULsybjh\n\
tsr/17AiuKnagQ+1qlLlGA==\n\
-----END PRIVATE KEY-----";

const TEST_CLI_PEM: &str = "-----BEGIN CERTIFICATE-----\n\
MIIC/jCCAeagAwIBAgIUFXHEGbLfSra/ygCv/CPlh4lb5acwDQYJKoZIhvcNAQEL\n\
BQAwFDESMBAGA1UEAwwJSUhCVGVzdENBMB4XDTI2MTIwNzE5MDIzMFoXDTM2MTIw\n\
NDE5MDIzMFowGjEYMBYGA1UEAwwPaWhiLXNvYXAtY2xpZW50MIIBIjANBgkqhkiG\n\
9w0BAQEFAAOCAQ8AMIIBCgKCAQEA69zGyQ5OkypbY+V8Stx6TLHMP7YaRGL/9w20\n\
3SH47tNJI/llp7QqF2Qil8J8zkLtcfgCusoJI/1/ttRKxSQDo6QJ3xiQprxfOjpA\n\
rW6PjnbYS89qNRrnU4WSHf6c3aC0HP0urVIr+z4A9ma7AJeo/ZK6bI1SsvhNRr1V\n\
ktvTzl5L5Tib1xTESo21AYpk9aqmGuFRgYq1Rndg5FiaHrM6B5h9ZEZjcNef5FP1\n\
9591UgSQqKWHda3T5weB1h4XN2Bmt7+SQ5IBj5sESvNWRH1VIHwL/mcxMlWU/sEd\n\
1dmVckFxvgrzL1LPl9XgMDDY3eQnIcYext91trUGpQHpBfwBUwIDAQABo0IwQDAd\n\
BgNVHQ4EFgQUkd4GpfuM3n0AS/NNGzW3SQL1kPMwHwYDVR0jBBgwFoAUcdfzcQ4Y\n\
qKcVkPYaYIP3+18H+NswDQYJKoZIhvcNAQELBQADggEBAIfpmpHZdLx7aw1kGLsr\n\
uoZlPrt5ptBZhBTGt7f23dOE9unLXlRrBP92hgK44k+v+V7YZsMypcR0L1GC8bEE\n\
pqPyhlz1SJXV6XErjWWdg5KXm/MhW4HJRjq1NPY+t2/trUzAivDrMgEazEokYz0B\n\
2QWegcCH+LdYir4TD7j0Qt2dB8D5SvcSHi9Bu+0c84qg5Q16ZXGqgGXiJ7dEg7QB\n\
2Se0d86Op7H554UUuUemHZn2LdPqDdHIKiYVXQUn3jKWaeo7A3wVDR+CUrroZJFl\n\
Dl4vg7EZ07paLb4EYzZIR6HkqOc7lUaLL6/a5KZDcIFGGzYV6Wen/xdC0Vk+uIaA\n\
QKA=\n\
-----END CERTIFICATE-----\n\
-----BEGIN PRIVATE KEY-----\n\
MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQDr3MbJDk6TKltj\n\
5XxK3HpMscw/thpEYv/3DbTdIfju00kj+WWntCoXZCKXwnzOQu1x+AK6ygkj/X+2\n\
1ErFJAOjpAnfGJCmvF86OkCtbo+OdthLz2o1GudThZId/pzdoLQc/S6tUiv7PgD2\n\
ZrsAl6j9krpsjVKy+E1GvVWS29POXkvlOJvXFMRKjbUBimT1qqYa4VGBirVGd2Dk\n\
WJoeszoHmH1kRmNw15/kU/X3n3VSBJCopYd1rdPnB4HWHhc3YGa3v5JDkgGPmwRK\n\
81ZEfVUgfAv+ZzEyVZT+wR3V2ZVyQXG+CvMvUs+X1eAwMNjd5Cchxh7G33W2tQal\n\
AekF/AFTAgMBAAECggEALVObxhagRgrdTkjTRoWxYRzIDjRePucxnpY9PEPjlW34\n\
P9gVT5HBhwZA2Z5QIslc3UqWp7Pc5tQ4H3gTuGgP5PpIxV1wqwJHYKbCODInl27C\n\
aWs+U19MtlHUfzwnhDX2dx22wysn9Zv4TmH2rQn4OWbhuau9CVTLcP1AvTzOqvk4\n\
tJLmYswnVvlB5cqMOiERw9sRc/WWL/6UWBeSrIHtvDgEMKomYFw7MHkieLRVvtCM\n\
JwFhmViBbVvGFzOVN3uDTcyZ5KyvkdFoxpqDXI6RuqCygdMMxCsmdy2I24iPqJ4p\n\
c0jT3IhF9BpUAQJacZVOhmllfa7w5Vv9uCOMEwNwhQKBgQD4B8gEO4HVMQHGOeHQ\n\
78Ufejqj9KrkvnNJNt8KsJaIyinXW4kjclEs2nXhi5MYLGT4gerlYW2VMi5zMztU\n\
E4FQCRXDwhsC2kWI2Li7HXbIkpYs7TSV1OkFIDj8NyzVRNno9pJEfQIJQ4nUpS+h\n\
919rVN+cY9eH9rKSIFXUwFg3DQKBgQDzcOe8X8C0wriANr43GPy10Q/HdKT8uBeu\n\
ITHAiXLsABpBZ6qevC2H46MicLovfbEDwgBPRnHYh1p8cyVXw9MpUK+6Vh4II8HU\n\
b0P8xKr5HPyVUqMcfmKJ019i7+aGPmFswqszVsC46AC2qdzu0xdyZcbAXDZ+pn3/\n\
O5AoGWEB3wKBgHt0/BVHPXfNnfF6LDGgt0DUyU2E4m9bcOz3eAvNHBDYd/0vHdLb\n\
+xXVY6mxnLUCm/uqRy6H0VDbGo3S6WwPDWW2L/QxsNo5pTTZkxHoN5Dcjg2swGj4\n\
Aki/4j2AhTteuwyfduzKQHI2AOwskMoQ5Jj7NRaWB9kwbXAY0kBEwWQdAoGAUTBp\n\
iPCiU2bRo6kePT/vIDAuRAYJ9GLtOtzFPAJbOow6NW/+flwiDz0DLjxMTARuYeN0\n\
uPu0glN6ASFh5ehgZ1oKkWmhMHPEdDX7hbSNlPFu59ocnickc/TzzgpWZpUtZtlx\n\
wXiAY+q0OjdigKAUJMn+xC682fZq9RGHXWhBax8CgYBsyAo/yc5pDMN89cKWBYLB\n\
tL2t02Es9Er71lE6nPZ+zVA9UCPRMVcv7L/pJ7KNqEBCWJ6lu+pwHz4qpZ3asKEp\n\
UVmtyxoZx9OOxXzY7E1f3kPLtn7JmsP6woc3gYXgZlnP4trbkGWzeQvTcFKSuz2g\n\
dJtFGB0VRUHLUOcLUv4Pdw==\n\
-----END PRIVATE KEY-----";

#[tokio::test]
async fn https_and_mtls_endpoint_delivers_and_presents_client_certificate() {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::{RootCertStore, server::WebPkiClientVerifier};

    let ca_cert = CertificateDer::from_pem_slice(TEST_CA_CERT_PEM.as_bytes()).unwrap();
    let mut ca_store = RootCertStore::empty();
    ca_store.add(ca_cert.clone()).unwrap();
    // On the workspace's named provider, not the process default, which is
    // ambiguous here and panics (`ihb_tls::provider`, `spec/12` §5.8.5).
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(ca_store), ihb_tls::provider())
            .build()
            .unwrap();
    let srv_cert = CertificateDer::pem_slice_iter(TEST_SRV_CERT_PEM.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let srv_key = PrivateKeyDer::from_pem_slice(TEST_SRV_KEY_PEM.as_bytes()).unwrap();
    let srv_config = ihb_tls::server_builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(srv_cert, srv_key)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(srv_config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_clone = Arc::clone(&requests);

    let server_task = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            let requests_clone = Arc::clone(&requests_clone);
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                requests_clone.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0_u8; 4096];
                let _ = tls.read(&mut buf).await;
                let body = "<Envelope><Status>AA</Status></Envelope>";
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = tls.write_all(reply.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });

    let dir = std::env::temp_dir().join(format!("soap-sender-mtls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cli_path = dir.join("client.pem");
    std::fs::write(&cli_path, TEST_CLI_PEM).unwrap();

    // Without client cert, mTLS server rejects handshake.
    let mut no_cert = SoapClient::new(Endpoint {
        url: format!("https://127.0.0.1:{}/soap", addr.port()),
        timeout: Duration::from_secs(5),
        api_key: None,
        client_cert_path: None,
    })
    .with_extra_roots(vec![ca_cert.clone()]);
    assert!(matches!(
        no_cert.deliver(MESSAGE).await,
        Err(DeliveryError::Connection(_))
    ));

    // With client cert, mTLS succeeds.
    let mut with_cert = SoapClient::new(Endpoint {
        url: format!("https://127.0.0.1:{}/soap", addr.port()),
        timeout: Duration::from_secs(5),
        api_key: None,
        client_cert_path: Some(cli_path),
    })
    .with_extra_roots(vec![ca_cert]);
    assert!(with_cert.deliver(MESSAGE).await.unwrap().is_accepted());
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let _ = std::fs::remove_dir_all(&dir);
    let _ = server_task.await;
}
