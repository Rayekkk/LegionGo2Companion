// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Lenovo's Legion Space service: which firmware it offers, and the images.
//!
//! Two fixed API paths are asked for one of the two reviewed models, with an all-zero version and no serial number; of
//! the answers only a version and a file on Lenovo's one download host are used. They choose an image, they do not
//! vouch for it: [`super::image`] does. A redirect is never followed.

use std::time::Duration;

use dk::net::{Cancel, NetError, Response};
use dk::{Error, Value};
use tokio::time::Instant;

use super::hw::{Get, Hw};
use super::image::{Each, MAX_IMAGE, MIN_IMAGE, Part, is_date, refuse};

const API_HOST: &str = "gms.service.lenovo.com";
const API: &str = "https://gms.service.lenovo.com/game";
const FILE_HOST: &str = "s3.service.lenovo.com";
const FILES: &str = "https://s3.service.lenovo.com/legion/cms/package/";
const MAX_BODY: usize = 128 * 1024;
/// The service answers in about 0.2 s, but on 2026-10-17 a third to a half of its replies were HTTP 500 after 10 s,
/// sometimes several in a row: short attempts are repeated until the shared time is up.
const REQUEST: Duration = Duration::from_secs(3);
const CHECK: Duration = Duration::from_secs(85);
const RETRY: Duration = Duration::from_millis(500);
const DOWNLOAD: Duration = Duration::from_secs(35);

/// What Lenovo offers for one component.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    /// `260310A`.
    pub version: String,
    /// Where its image is.
    pub url: String,
}

/// The class of a refusal about the catalog.
pub const CATALOG_ERROR: &str = "CatalogError";

/// The catalog is not what this code was written for: trying again does not help.
fn changed(text: &str) -> Error {
    let text = format!("{text} Try again later; if it stays, check for a Companion update.");
    Error::new(CATALOG_ERROR, text).into_refusal()
}

/// `v26.03.10.01` as the controllers write it, `260310A`.
pub fn raw_version(value: &Value) -> Result<String, Error> {
    let unsupported = || changed("Lenovo returned an unsupported version format.");
    let fields = value.as_str().and_then(|v| v.strip_prefix('v'));
    let fields: Vec<&str> = fields.ok_or_else(unsupported)?.split('.').collect();
    let two = |f: &&str| f.len() == 2 && f.bytes().all(|b| b.is_ascii_digit());
    if fields.len() != 4 || !fields.iter().all(two) {
        return Err(unsupported());
    }
    let number = |at: usize| fields[at].parse::<i64>().unwrap_or(99);
    let revision = match number(3) {
        0 => '0',
        n @ 1..=6 => char::from(b'A' + n as u8 - 1),
        _ => return Err(unsupported()),
    };
    if !is_date(2000 + number(0), number(1), number(2)) {
        return Err(changed("Lenovo returned an invalid firmware date."));
    }
    Ok(format!("{}{}{}{revision}", fields[0], fields[1], fields[2]))
}

/// A file on Lenovo's download host with a plain name, nothing else.
pub fn valid_image_url(url: &str) -> bool {
    let name = url.strip_prefix(FILES).and_then(|n| n.strip_suffix(".bin"));
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    name.is_some_and(|n| (1..=128).contains(&n.len()) && n.bytes().all(plain))
}

/// The service's names for a component.
fn target(part: Part) -> (i64, &'static str) {
    match part {
        Part::Left => (62, "com.lenovo.legionspace.lhandle.sanyi"),
        Part::Right => (63, "com.lenovo.legionspace.rhandle.sanyi"),
        Part::Receiver => (58, "com.lenovo.legionspace.rx"),
    }
}

/// An integer, not a float or a bool.
fn int(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

/// The offer in an answer; `None`: there is none.
pub fn candidate(body: &Value, part: Part) -> Result<Option<Offer>, Error> {
    let code = int(body, "code")
        .ok_or_else(|| changed("Lenovo returned an unsupported catalog response."))?;
    let data = body.get("data").unwrap_or(&Value::Null);
    if code == 201 && data.is_null() {
        return Ok(None);
    }
    let [entry] = data.as_array().map_or(&[][..], Vec::as_slice) else {
        return Err(changed("Lenovo returned an ambiguous firmware selection."));
    };
    if code != 200 {
        return Err(changed("Lenovo returned an ambiguous firmware selection."));
    }
    let (terminal, package) = target(part);
    if int(entry, "terminalId") != Some(terminal)
        || entry.get("packageEname").and_then(Value::as_str) != Some(package)
        || int(entry, "updateType") != Some(2)
    {
        return Err(changed("Lenovo catalog component identity does not match."));
    }
    // versionName is for people and packageSize is rounded: neither says what the image is
    let version = raw_version(entry.get("versionCode").unwrap_or(&Value::Null))?;
    let url = entry.get("packageUrl").and_then(Value::as_str);
    let url = url.filter(|url| valid_image_url(url));
    let url = url.ok_or_else(|| changed("Lenovo returned an unsupported firmware location."))?;
    Ok(Some(Offer {
        version,
        url: url.to_owned(),
    }))
}

/// The region of the service's configuration, when it still is the service and names this model.
pub fn region(body: &Value, model: &str) -> Result<String, Error> {
    let data = body.get("data").filter(|d| d.is_object());
    let data = data.filter(|_| int(body, "code") == Some(200));
    let data = data.ok_or_else(|| changed("Lenovo catalog configuration is unavailable."))?;
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    if text(data, "gameDomain").as_deref() != Some(API) {
        return Err(changed(
            "Lenovo changed the catalog service. Review is required.",
        ));
    }
    let area = text(data, "areaCode")
        .filter(|a| a.len() == 2 && a.bytes().all(|b| b.is_ascii_uppercase()))
        .ok_or_else(|| changed("Lenovo catalog region is not confirmed."))?;
    let machines = data.pointer("/extend/MachineAdaption");
    let machines = machines.and_then(Value::as_array);
    let named = |m: &Value| {
        text(m, "MachineName").as_deref() == Some(model)
            && text(m, "MachineType").as_deref() == Some("Legion Go 2")
    };
    match machines.is_some_and(|machines| machines.iter().any(named)) {
        true => Ok(area),
        false => Err(changed(
            "The reviewed Legion Go 2 model is absent from the catalog.",
        )),
    }
}

/// A failure that may pass on its own: an error of the server, a timeout, a connection that broke. Without a network
/// the name lookup fails, which is final: the user hears of it at once.
fn transient(error: &NetError) -> bool {
    const PASSING: [&str; 9] = [
        "timed out",
        "took too long",
        "dropped",
        "connection closed",
        "connection error",
        "[Errno 32]",
        "[Errno 103]",
        "[Errno 104]",
        "[Errno 111]",
    ];
    match error.status {
        Some(status) => status >= 500,
        None => !error.tls && PASSING.iter().any(|text| error.message.contains(text)),
    }
}

/// Why a request failed, for the user. `what` was being fetched.
fn reason(error: &NetError, what: &str) -> Error {
    let fail = |text: String| Error::new(CATALOG_ERROR, text).into_refusal();
    match error.status {
        Some(status) if status >= 500 => {
            return fail(format!(
                "Lenovo's service has a problem (HTTP {status}). Try again later."
            ));
        }
        Some(status) => {
            return changed(&format!(
                "Lenovo's service did not return the {what} (HTTP {status})."
            ));
        }
        None => {}
    }
    if error.kind == "Damaged" {
        return changed(&format!("Lenovo returned invalid {what} data."));
    }
    if error.tls {
        return fail(
            "The secure connection to Lenovo could not be verified. Check the console's date and time."
                .into(),
        );
    }
    if error.kind == "TooLarge" {
        return changed(&format!("Lenovo's {what} exceeds the size limit."));
    }
    if error.message.contains("redirected") {
        return changed(&format!("Lenovo redirected the {what}. Nothing was used."));
    }
    if error.message == "cancelled" {
        return fail("The controller updater is closed.".into());
    }
    fail("Lenovo could not be reached. Check the internet connection and try again.".into())
}

/// The body of an answer that is whole and not encoded.
fn body(response: Response) -> Result<Vec<u8>, NetError> {
    if response.status != 200 {
        return Err(NetError {
            status: Some(response.status),
            ..damaged(&format!("HTTP {}", response.status))
        });
    }
    match response.header("content-encoding").unwrap_or("identity") {
        "identity" => Ok(response.body),
        _ => Err(damaged("an encoded answer")),
    }
}

fn damaged(message: &str) -> NetError {
    NetError {
        kind: "Damaged",
        message: message.into(),
        status: None,
        tls: false,
    }
}

/// Ask one of the API's paths; server errors and timeouts are tried again until `deadline`.
async fn ask(
    hw: &dyn Hw,
    cancel: &Cancel,
    url: &str,
    deadline: Instant,
) -> Result<Value, NetError> {
    let get = Get {
        url,
        host: API_HOST,
        limit: MAX_BODY,
        deadline: REQUEST,
        cancel,
    };
    loop {
        let answer = hw.get(&get).await.and_then(body);
        match answer {
            Err(e) if transient(&e) && Instant::now() + REQUEST < deadline => {
                tokio::time::sleep(RETRY).await;
            }
            Err(e) => return Err(e),
            Ok(data) => {
                return dk::json::parse(&data, None).map_err(|_| damaged("no strict JSON"));
            }
        }
    }
}

/// The offers for the console Lenovo calls `model`. `log` hears why a request failed.
pub async fn check(
    hw: &dyn Hw,
    cancel: &Cancel,
    model: &str,
    log: &dyn Fn(&NetError),
) -> Result<Each<Option<Offer>>, Error> {
    let deadline = Instant::now() + CHECK;
    let ask = async |url: String| {
        ask(hw, cancel, &url, deadline).await.map_err(|e| {
            log(&e);
            reason(&e, "catalog")
        })
    };
    let url = format!("{API}/api/getBaseUrls?source=1&language=en&modelName=Legion+Go+2");
    let area = region(&ask(url).await?, model)?;
    let mut offers = [None, None, None];
    for part in Part::ALL {
        let (terminal, package) = target(part);
        let url = format!(
            "{API}/api/queryPackageInfo?modelName={}&sn=&countryCode={area}&packageCode={package}&terminalId={terminal}\
             &packageVer=v00.00.00.00",
            model.replace(' ', "+")
        );
        offers[part as usize] = candidate(&ask(url).await?, part)?;
    }
    Ok(offers)
}

/// The image of an offer, not checked yet.
pub async fn download(
    hw: &dyn Hw,
    cancel: &Cancel,
    offer: &Offer,
    log: &dyn Fn(&NetError),
) -> Result<Vec<u8>, Error> {
    if !valid_image_url(&offer.url) {
        return Err(refuse("Invalid Lenovo firmware location."));
    }
    let get = Get {
        url: &offer.url,
        host: FILE_HOST,
        limit: MAX_IMAGE,
        deadline: DOWNLOAD,
        cancel,
    };
    let data = hw.get(&get).await.and_then(body);
    let data = data.map_err(|e| {
        log(&e);
        reason(&e, "firmware file")
    })?;
    match data.len() < MIN_IMAGE {
        true => Err(refuse("Lenovo returned an unexpected firmware size.")),
        false => Ok(data),
    }
}
