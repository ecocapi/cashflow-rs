use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn records(path: &str) -> Vec<Value> {
    let mut r = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path(path)
        .unwrap();
    let headers = r.headers().unwrap().clone();
    r.records()
        .map(|r| {
            Value::Object(
                headers
                    .iter()
                    .zip(r.unwrap().iter())
                    .map(|(k, v)| (k.into(), Value::String(v.into())))
                    .collect::<Map<_, _>>(),
            )
        })
        .collect()
}
struct Server {
    child: Child,
    addr: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let child = Command::new(env!("CARGO_BIN_EXE_cfcalc-api"))
            .env("CFCALC_ADDR", &addr)
            .env("CFCALC_THREADS", "2")
            .env("CFCALC_INDICATORS", "CBKEY1M=data/cbkey1m.csv")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let server = Self { child, addr };
        let start = Instant::now();
        while TcpStream::connect(&server.addr).is_err() {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }
        server
    }
    fn request(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = body.to_string();
        let mut stream = TcpStream::connect(&self.addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(stream,"{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (
            status,
            serde_json::from_str(body).unwrap_or_else(|e| panic!("HTTP {status}: {e}: {body}")),
        )
    }
}
fn curves() -> Value {
    json!([{"scenario":"BASE","curve_date":"2022-08-31","currency":"RUB","points":[{"tenor_days":365,"zero_rate_percent":8.0}]}])
}

#[test]
fn actual_http_endpoints_isolate_errors_report_warnings_and_agree_on_npv() {
    let server = Server::start();
    assert_eq!(server.request("GET", "/api/v1/health", Value::Null).0, 200);
    let all = records("data/prepayments_deals.csv");
    let mut good = all[0].clone();
    good["accrued_interest"] = json!(-100.0);
    let mut bad = all[1].clone();
    bad["current_principal_amt"] = json!("bad");
    let records = vec![good, bad];
    let (status, response) = server.request(
        "POST",
        "/api/v1/valuations",
        json!({"deals":records,"curves":curves(),"include_cashflows":true}),
    );
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["rejected_total"], 1);
    assert_eq!(response["deals"].as_array().unwrap().len(), 1);
    assert!(response["deals"][0]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["code"] == "accrued_interest_reset"));
    let npv = response["scenarios"][0]["total"]["npv"].as_f64().unwrap();
    assert!(npv.is_finite());
    let (status, created) = server.request("POST", "/api/v1/portfolios", json!({}));
    assert_eq!(status, 201);
    let id = created["id"].as_str().unwrap();
    let (status, upload) = server.request(
        "POST",
        &format!("/api/v1/portfolios/{id}/deals"),
        json!({"deals":records}),
    );
    assert_eq!(status, 200);
    assert_eq!(upload["accepted"], 1);
    assert_eq!(upload["rejected_total"], 1);
    assert!(upload["warnings_total"].as_u64().unwrap() > 0);
    let (status, sealed) =
        server.request("POST", &format!("/api/v1/portfolios/{id}/seal"), json!({}));
    assert_eq!(status, 200, "{sealed}");
    assert_eq!(sealed["valid"], 1);
    let (status, valued) = server.request(
        "POST",
        &format!("/api/v1/portfolios/{id}/valuations"),
        json!({"as_of":"2022-08-31","curve_sets":[{"name":"test","curves":[{"scenario":"BASE","currency":"RUB","points":[{"tenor_days":365,"zero_rate_percent":8.0}]}]}]}),
    );
    assert_eq!(status, 200, "{valued}");
    let got = valued["sets"][0]["npv"]["BASE"].as_f64().unwrap();
    assert!((got - npv).abs() < npv.abs() * 1e-10);
}

#[test]
fn original_data_is_handled_consistently_by_both_http_paths() {
    // Merge of `integration`: behaviour models without `prepayment_*` settings are accepted
    // and left to the request's prepayment policy (none here: contractual schedules).
    let server = Server::start();
    let all = records("data/deals.csv");
    let (status,response)=server.request("POST","/api/v1/valuations",json!({"deals":all,"curves":[
        {"scenario":"BASE","curve_date":"2022-08-31","currency":"RUB","points":[{"tenor_days":365,"zero_rate_percent":8.0}]},
        {"scenario":"BASE","curve_date":"2022-08-31","currency":"USD","points":[{"tenor_days":365,"zero_rate_percent":4.0}]}
    ]}));
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["rejected_total"], 0);
    assert_eq!(response["scenarios"][0]["failed"], 0);
    assert_eq!(response["deals"].as_array().unwrap().len(), 55);
    let (_, created) = server.request("POST", "/api/v1/portfolios", json!({}));
    let id = created["id"].as_str().unwrap();
    let (status, upload) = server.request(
        "POST",
        &format!("/api/v1/portfolios/{id}/deals"),
        json!({"deals":all}),
    );
    assert_eq!(status, 200);
    assert_eq!(upload["accepted"], 55);
    assert_eq!(upload["rejected_total"], 0);
}

#[test]
fn cli_finishes_valid_rows_after_a_bad_row_and_exports_new_components() {
    let directory = std::env::temp_dir().join(format!("cashflow-cli-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path("data/prepayments_deals.csv")
        .unwrap();
    let headers = reader.headers().unwrap().clone();
    let mut rows: Vec<Vec<String>> = reader
        .records()
        .take(3)
        .map(|r| r.unwrap().iter().map(String::from).collect())
        .collect();
    let amount = headers
        .iter()
        .position(|c| c == "current_principal_amt")
        .unwrap();
    rows[1][amount] = "bad".into();
    let input = directory.join("input.csv");
    let mut w = csv::WriterBuilder::new()
        .delimiter(b';')
        .from_path(&input)
        .unwrap();
    w.write_record(&headers).unwrap();
    for r in rows {
        w.write_record(r).unwrap();
    }
    w.flush().unwrap();
    let flows = directory.join("flows.csv");
    let summary = directory.join("summary.csv");
    let output = Command::new(env!("CARGO_BIN_EXE_cfcalc"))
        .args([
            "--deals",
            input.to_str().unwrap(),
            "--discount-curve",
            "data/demo_curves.csv",
            "--out",
            flows.to_str().unwrap(),
            "--summary",
            summary.to_str().unwrap(),
            "--chunk-size",
            "2",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ok: 2  errors: 1"), "{stderr}");
    let mut r = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path(summary)
        .unwrap();
    let headers = r.headers().unwrap().clone();
    assert!(headers.iter().any(|c| c == "prepayment"));
    assert_eq!(r.records().count(), 3);
    let text = std::fs::read_to_string(flows).unwrap();
    assert!(text.contains("PREPAYMENT"));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn delta_npv_uses_base_by_name_and_only_compares_matched_deals() {
    let server = Server::start();
    let a = records("data/prepayments_deals.csv")[0].clone();
    let mut usd = a.clone();
    usd["deal_id"] = json!(999);
    usd["currency_id"] = json!("USD");
    let base_rub = curves()[0].clone();
    let mut base_usd = base_rub.clone();
    base_usd["currency"] = json!("USD");
    let mut up = base_rub.clone();
    up["scenario"] = json!("UP");
    up["points"][0]["zero_rate_percent"] = json!(11.0);

    let (status, response) = server.request(
        "POST",
        "/api/v1/valuations",
        json!({
            "deals":[a.clone(),usd], "curves":[up,base_rub,base_usd], "scenarios":["UP","BASE"]
        }),
    );
    assert_eq!(status, 200, "{response}");
    let row = &response["scenarios"][0];
    let deal = &response["deals"][0]["scenarios"];
    let difference =
        deal[0]["summary"]["npv"].as_f64().unwrap() - deal[1]["summary"]["npv"].as_f64().unwrap();
    assert!(difference < 0.0);
    assert!((row["delta_npv"].as_f64().unwrap() - difference).abs() < 1e-8);
    assert_eq!(row["delta_npv_deals"], 1);
    assert_eq!(response["scenarios"][1]["ok"], 2);
    assert_eq!(response["scenarios"][1]["delta_npv"], 0.0);
    assert!(response["deals"][1]["scenarios"][0]
        .get("delta_npv")
        .is_none());

    let (status, no_base) = server.request(
        "POST",
        "/api/v1/valuations",
        json!({
            "deals":[a.clone()], "curves":[up], "scenarios":["UP"]
        }),
    );
    assert_eq!(status, 200, "{no_base}");
    assert!(no_base["scenarios"][0].get("delta_npv").is_none());
    assert!(no_base["deals"][0]["scenarios"][0]
        .get("delta_npv")
        .is_none());

    let (_, created) = server.request("POST", "/api/v1/portfolios", json!({}));
    let id = created["id"].as_str().unwrap();
    assert_eq!(
        server
            .request(
                "POST",
                &format!("/api/v1/portfolios/{id}/deals"),
                json!({"deals":[a],"group":"main"})
            )
            .0,
        200
    );
    assert_eq!(
        server
            .request("POST", &format!("/api/v1/portfolios/{id}/seal"), json!({}))
            .0,
        200
    );
    let mut base_set = base_rub.clone();
    let mut up_set = up.clone();
    base_set.as_object_mut().unwrap().remove("curve_date");
    up_set.as_object_mut().unwrap().remove("curve_date");
    let (status, valued) = server.request("POST", &format!("/api/v1/portfolios/{id}/valuations"),
        json!({"as_of":"2022-08-31","curve_sets":[{"name":"test","curves":[up_set,base_set]}], "scenarios":["UP","BASE"]}));
    assert_eq!(status, 200, "{valued}");
    let set = &valued["sets"][0];
    assert!((set["delta_npv"]["UP"].as_f64().unwrap() - difference).abs() < 1e-8);
    assert_eq!(set["delta_npv"]["BASE"], 0.0);
    let group = &valued["groups"][0];
    assert_eq!(
        (&group["name"], &group["valued"]),
        (&json!("main"), &json!(1))
    );
    assert_eq!(&group["sets"][0], set);
}

#[test]
fn cli_and_both_http_paths_use_the_same_dated_forecast() {
    let dir = std::env::temp_dir().join(format!("cashflow-forecast-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("deals.csv");
    let forecast = dir.join("rates.csv");
    std::fs::write(&input, concat!(
        "deal_id;discriminator;currency_id;deal_dttm;report_dttm;maturity_dttm;current_principal_amt;",
        "rate_type_cd;day_convention_cd;interest_rate;base_indicator;coeff_index;current_period_interest_rate;",
        "current_period_base_indicator_rate;repricing_dttm_schedule;accrued_interest\n",
        "100;SIMPLE;RUB;2022-08-01;2022-08-31;2022-09-30;36500;FLOAT;ACT/365;0.02;CBKEY1M;0.5;",
        "0.03;0.02;2022-09-15;0\n"
    )).unwrap();
    std::fs::write(
        &forecast,
        concat!(
            "forecast_as_of;effective_date;rate_percent\n",
            "2022-08-31;2022-09-15;10\n",
            "2022-09-01;2022-09-15;50\n"
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cfcalc"))
        .arg("--deals")
        .arg(&input)
        .args([
            "--discount-curve",
            "data/demo_curves.csv",
            "--repricing-rates",
            "--forecast",
        ])
        .arg(format!("CBKEY1M={}", forecast.display()))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut csv = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_reader(output.stdout.as_slice());
    let flows = csv
        .deserialize::<std::collections::HashMap<String, String>>()
        .map(|r| r.unwrap())
        .collect::<Vec<_>>();
    let flow = |kind: &str| flows.iter().find(|r| r["event_type"] == kind).unwrap();
    // 15 days at 3% + 2%, then 15 days at 2% + 0.5 * 10%.
    assert_eq!(flow("INTEREST")["interest_cf"], "180.00");
    assert!((flow("REPRICING")["repricing_rate"].parse::<f64>().unwrap() - 0.07).abs() < 1e-10);
    let deals = records(input.to_str().unwrap());
    std::fs::remove_file(input).unwrap();
    std::fs::remove_file(forecast).unwrap();
    std::fs::remove_dir(dir).unwrap();

    let server = Server::start();
    let indicators = json!([{"code":"CBKEY1M","forecast_as_of":"2022-08-31",
        "points":[{"effective_date":"2022-09-15","rate_percent":10.0}]}]);
    let (status, response) = server.request(
        "POST",
        "/api/v1/valuations",
        json!({"deals":deals,"curves":curves(),"indicators":indicators}),
    );
    assert_eq!(status, 200, "{response}");
    let total = &response["scenarios"][0]["total"];
    assert!((total["main_interest"].as_f64().unwrap() - 180.0).abs() < 1e-8);
    let (status, created) = server.request(
        "POST",
        "/api/v1/portfolios",
        json!({"indicators":indicators}),
    );
    assert_eq!(status, 201, "{created}");
    let path = format!("/api/v1/portfolios/{}", created["id"].as_str().unwrap());
    assert_eq!(
        server
            .request("POST", &format!("{path}/deals"), json!({"deals":deals}))
            .0,
        200
    );
    assert_eq!(
        server.request("POST", &format!("{path}/seal"), json!({})).0,
        200
    );
    let (status, result) = server.request("POST", &format!("{path}/valuations"),
        json!({"as_of":"2022-08-31","curve_sets":[{"name":"test","curves":[{"scenario":"BASE","currency":"RUB","points":[{"tenor_days":365,"zero_rate_percent":8.0}]}]}]}));
    assert_eq!(status, 200, "{result}");
    let npv = result["sets"][0]["npv"]["BASE"].as_f64().unwrap();
    assert!((npv - total["npv"].as_f64().unwrap()).abs() < 1e-8);
}
