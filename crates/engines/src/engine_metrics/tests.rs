use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;

fn sample_text() -> &'static str {
    r#"# HELP basalt_requests_running Requests running now
# TYPE basalt_requests_running gauge
basalt_requests_running{model_name="qwen"} 2
basalt_requests_running{model_name="ernie"} 1
basalt_requests_waiting 3
basalt_requests_running_peak 5
basalt_requests_waiting_peak 7
basalt_request_slots 4
basalt_kv_cache_used_tokens 1500
basalt_kv_cache_capacity_tokens 6000
basalt_kv_cache_used_tokens_peak 2400
basalt_requests_preempted 2
basalt_preemptions_total 9
basalt_preemption_seconds_total 12.5
basalt_kv_refused_total{reason="admit",model_name="qwen"} 4
basalt_kv_refused_total{reason="grow",model_name="qwen"} 1
basalt_kv_refused_total{reason="other"} 2
basalt_request_queue_time_seconds_bucket{le="0.1",model_name="qwen"} 5
basalt_request_queue_time_seconds_bucket{le="0.5",model_name="qwen"} 9
basalt_request_queue_time_seconds_bucket{le="+Inf",model_name="qwen"} 10
basalt_request_queue_time_seconds_bucket{le="0.5",model_name="ernie"} 1
basalt_request_queue_time_seconds_bucket{le="+Inf",model_name="ernie"} 2
basalt_request_queue_time_seconds_sum{model_name="qwen"} 3.2
basalt_request_queue_time_seconds_count{model_name="qwen"} 10
basalt_request_queue_time_seconds_sum{model_name="ernie"} 0.4
basalt_request_queue_time_seconds_count{model_name="ernie"} 2
basalt_unknown_metric 123
"#
}

#[test]
fn parses_prometheus_samples_labels_escapes_and_specials() {
    let text = r#"
# comment
basalt_requests_running{model_name="qwen\"x",note="a\\b\nc"} 2.5e1 1700000000000
basalt_requests_waiting 3
nan_metric NaN
pos_inf +Inf
neg_inf -Inf
bad line without value
broken{label="unterminated 5
invalid-name 5
"#;
    let samples = parse_prometheus(text);
    assert_eq!(samples.len(), 5);
    assert_eq!(samples[0].name, "basalt_requests_running");
    assert_eq!(
        samples[0].labels.get("model_name").map(String::as_str),
        Some("qwen\"x")
    );
    assert_eq!(
        samples[0].labels.get("note").map(String::as_str),
        Some("a\\b\nc")
    );
    assert_eq!(samples[0].value, 25.0);
    assert_eq!(samples[1].value, 3.0);
    assert!(samples[2].value.is_nan());
    assert_eq!(samples[3].value, f64::INFINITY);
    assert_eq!(samples[4].value, f64::NEG_INFINITY);
}

#[test]
fn aggregates_histogram_counters_gauges_and_high_water_marks() {
    let snapshot = EngineMetricsSnapshot::from_prometheus(sample_text());
    assert_eq!(snapshot.requests_running, Some(3.0));
    assert_eq!(snapshot.requests_waiting, Some(3.0));
    assert_eq!(snapshot.request_slots, Some(4.0));
    assert_eq!(snapshot.requests_running_peak, Some(5.0));
    assert_eq!(snapshot.requests_waiting_peak, Some(7.0));
    assert_eq!(snapshot.kv_used_tokens, Some(1500.0));
    assert_eq!(snapshot.kv_capacity_tokens, Some(6000.0));
    assert_eq!(snapshot.kv_utilization_pct, Some(25.0));
    assert_eq!(snapshot.kv_used_peak_tokens, Some(2400.0));
    assert_eq!(snapshot.requests_preempted, Some(2.0));
    assert_eq!(snapshot.preemptions_total, Some(9.0));
    assert_eq!(snapshot.preemption_seconds_total, Some(12.5));
    assert_eq!(snapshot.kv_refused_admit, Some(4.0));
    assert_eq!(snapshot.kv_refused_grow, Some(1.0));
    assert_eq!(snapshot.kv_refused_total, Some(7.0));
    assert_eq!(snapshot.queue_wait_count, Some(12.0));
    assert_eq!(snapshot.queue_wait_sum_seconds, Some(3.6));
    assert_eq!(snapshot.queue_wait_avg_seconds, Some(0.3));
    // p95 falls in the +Inf bucket, so the largest finite bound is the best estimate.
    assert_eq!(snapshot.queue_wait_p95_seconds, Some(0.5));
}

#[test]
fn missing_metrics_stay_none_and_non_finite_values_are_ignored() {
    let snapshot = EngineMetricsSnapshot::from_prometheus(
        "basalt_kv_cache_used_tokens NaN\nbasalt_kv_cache_capacity_tokens +Inf\nunknown 1\n",
    );
    assert_eq!(snapshot.kv_used_tokens, None);
    assert_eq!(snapshot.kv_capacity_tokens, None);
    assert_eq!(snapshot.kv_utilization_pct, None);
    assert_eq!(snapshot.request_slots, None);
    assert_eq!(snapshot.queue_wait_count, None);
    assert_eq!(snapshot.queue_wait_avg_seconds, None);
    assert_eq!(snapshot.kv_refused_total, None);
}

#[test]
fn merges_status_slots_and_elastic_capacity_fallback() {
    let mut snapshot = EngineMetricsSnapshot::from_prometheus("basalt_kv_cache_used_tokens 500\n");
    snapshot.merge_status_json(&serde_json::json!({
        "slots": 4,
        "context": {"elastic_kv_ceiling": 2000},
        "unknown": true
    }));
    assert_eq!(snapshot.request_slots, Some(4.0));
    assert_eq!(snapshot.kv_capacity_tokens, Some(2000.0));
    assert_eq!(snapshot.kv_utilization_pct, Some(25.0));

    let mut multi = EngineMetricsSnapshot::default();
    multi.merge_status_json(&serde_json::json!({
        "models": [{"slots": 2}, {"request_slots": 6}]
    }));
    assert_eq!(multi.request_slots, Some(8.0));
}

#[test]
fn parses_cache_clear_example_and_unknown_fields() {
    let body = r#"{"status":"ok","conversations":3,"ram_mib":120,"disk_conversations":2,"disk_mib":900,"extra":"ignored","models":[{"model_name":"qwen","conversations":2,"ram_mib":100,"disk_conversations":1,"disk_mib":400,"unknown":5},{"name":"ernie","conversations":1}]}"#;
    let parsed = CacheClearResponse::from_json_body(body).expect("parse");
    assert_eq!(parsed.status.as_deref(), Some("ok"));
    assert_eq!(parsed.conversations, Some(3));
    assert_eq!(parsed.ram_mib, Some(120.0));
    assert_eq!(parsed.disk_conversations, Some(2));
    assert_eq!(parsed.disk_mib, Some(900.0));
    assert_eq!(parsed.raw_body, body);
    assert_eq!(parsed.models.len(), 2);
    assert_eq!(parsed.models[0].name.as_deref(), Some("qwen"));
    assert_eq!(parsed.models[0].conversations, Some(2));
    assert_eq!(parsed.models[0].disk_mib, Some(400.0));
    assert_eq!(parsed.models[1].name.as_deref(), Some("ernie"));
    assert_eq!(parsed.models[1].ram_mib, None);

    let minimal = CacheClearResponse::from_json_body(r#"{"status":"ok"}"#).expect("minimal");
    assert_eq!(minimal.conversations, None);
    assert!(minimal.models.is_empty());
    assert!(CacheClearResponse::from_json_body("[]").is_err());
    assert!(CacheClearResponse::from_json_body("not json").is_err());
}

struct MockResponse {
    status: u16,
    body: String,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn spawn_mock_server(
    expected_requests: usize,
    handler: impl Fn(&str, &str) -> MockResponse + Send + Sync + 'static,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("mock address");
    let handler = Arc::new(handler);
    let handle = thread::spawn(move || {
        for _ in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let header_end = loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break find_header_end(&buf).unwrap_or(buf.len()),
                    Ok(read) => {
                        buf.extend_from_slice(&chunk[..read]);
                        if let Some(pos) = find_header_end(&buf) {
                            break pos;
                        }
                    }
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end.min(buf.len())]).into_owned();
            let content_length = head
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let body_start = header_end.min(buf.len());
            while buf.len() < body_start + content_length {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => buf.extend_from_slice(&chunk[..read]),
                }
            }
            let body = String::from_utf8_lossy(
                &buf[body_start.min(buf.len())..(body_start + content_length).min(buf.len())],
            )
            .into_owned();
            let request_line = head.lines().next().unwrap_or_default();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default();
            let path = parts.next().unwrap_or_default();
            let response = handler(&format!("{method} {path}"), &body);
            let reason = match response.status {
                200 => "OK",
                404 => "Not Found",
                409 => "Conflict",
                _ => "Status",
            };
            let payload = format!(
                "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.status,
                reason,
                response.body.len(),
                response.body
            );
            let _ = stream.write_all(payload.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn fetch_engine_metrics_reads_prometheus_and_merges_status() {
    let (base, server) = spawn_mock_server(2, |request, _body| match request {
        "GET /metrics?format=prometheus" => MockResponse {
            status: 200,
            body: "basalt_kv_cache_used_tokens 500\n".to_owned(),
        },
        "GET /v1/status" => MockResponse {
            status: 200,
            body: r#"{"slots":3,"context":{"elastic_kv_ceiling":1000}}"#.to_owned(),
        },
        _ => MockResponse {
            status: 404,
            body: String::new(),
        },
    });
    let snapshot = fetch_engine_metrics(&base).expect("fetch");
    assert_eq!(snapshot.kv_used_tokens, Some(500.0));
    assert_eq!(snapshot.kv_capacity_tokens, Some(1000.0));
    assert_eq!(snapshot.request_slots, Some(3.0));
    assert_eq!(snapshot.kv_utilization_pct, Some(50.0));
    server.join().expect("mock server");
}

#[test]
fn fetch_engine_metrics_classifies_404_as_unsupported() {
    let (base, server) = spawn_mock_server(1, |_request, _body| MockResponse {
        status: 404,
        body: "not found".to_owned(),
    });
    let error = fetch_engine_metrics(&base).expect_err("unsupported");
    assert!(matches!(
        error,
        EngineMetricsError::Unsupported { status: 404 }
    ));
    assert!(error.is_unsupported());
    server.join().expect("mock server");
}

#[test]
fn fetch_engine_metrics_classifies_connection_failure_as_network() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    let error = fetch_engine_metrics(&format!("http://{addr}")).expect_err("network");
    assert!(
        matches!(error, EngineMetricsError::Network(_)),
        "got {error:?}"
    );
}

#[test]
fn clear_conversation_cache_posts_json_and_parses_models() {
    let (base, server) = spawn_mock_server(1, |request, body| {
        assert_eq!(request, "POST /v1/cache/clear");
        assert_eq!(body, "{}");
        MockResponse {
            status: 200,
            body: r#"{"status":"ok","conversations":3,"ram_mib":120,"disk_conversations":2,"disk_mib":900,"models":[{"model_name":"qwen","conversations":3,"ram_mib":120}]}"#.to_owned(),
        }
    });
    let response = clear_conversation_cache(&base).expect("clear");
    assert_eq!(response.status.as_deref(), Some("ok"));
    assert_eq!(response.conversations, Some(3));
    assert_eq!(response.ram_mib, Some(120.0));
    assert_eq!(response.models.len(), 1);
    assert_eq!(response.models[0].name.as_deref(), Some("qwen"));
    assert!(response.raw_body.contains("disk_mib"));
    server.join().expect("mock server");
}

#[test]
fn clear_conversation_cache_reports_http_status_and_engine_body() {
    let (base, server) = spawn_mock_server(1, |_request, _body| MockResponse {
        status: 409,
        body: r#"{"error":"model not loaded"}"#.to_owned(),
    });
    let error = clear_conversation_cache(&base).expect_err("conflict");
    assert!(error.contains("409"), "error was {error}");
    assert!(error.contains("model not loaded"), "error was {error}");
    server.join().expect("mock server");
}
