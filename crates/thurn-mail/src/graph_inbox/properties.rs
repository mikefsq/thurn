//! Graph doesn't accept a filtered expand on messages/delta. Match extended
//! properties by immutable ID AND server version, never by subject or date.
use super::*;

const PROPS: &str = "singleValueExtendedProperties";
const VERSION: &str = "changeKey";
const ETAG: &str = "@odata.etag";

struct Metadata {
    key: Option<String>,
    etag: Option<String>,
    properties: String,
}

#[derive(Default)]
pub(super) struct Cache {
    bulk: Option<HashMap<String, Metadata>>,
    persisted: bool,
    pub etag_only: usize,
    pub bulk_version_misses: usize,
    pub bulk_id_misses: usize,
    pub hits: usize,
    pub bulk_hits: usize,
    pub reads: usize,
}

fn marker<'a>(row: &'a Value, field: &str) -> Option<&'a str> {
    row[field].as_str().filter(|s| !s.is_empty())
}

fn version(row: &Value) -> Option<&str> {
    marker(row, VERSION).or_else(|| marker(row, ETAG))
}

// A saved Graph nextLink/deltaLink keeps its original $select. In particular,
// pre-upgrade pages can carry only an ETag, while the projection has both.
// Compare opaque markers of the same kind. Never infer one from the other.
fn same_version(row: &Value, key: Option<&str>, etag: Option<&str>) -> bool {
    let keys = marker(row, VERSION).zip(key);
    let tags = marker(row, ETAG).zip(etag);
    (keys.is_some() || tags.is_some())
        && keys.is_none_or(|(a, b)| a == b)
        && tags.is_none_or(|(a, b)| a == b)
}

pub(super) fn record(uid: u32, row: &Value) -> Option<(u32, String, String)> {
    // A missing property list may be a concurrent move or unsupported expansion.
    Some((
        uid,
        version(row)?.into(),
        serde_json::to_string(row[PROPS].as_array()?).ok()?,
    ))
}

impl Cache {
    pub(super) fn restore(
        &mut self,
        store: &Store,
        fid: i64,
        entries: &mut [Value],
    ) -> Result<Vec<usize>> {
        let mut missing = vec![];
        for (i, row) in entries.iter_mut().enumerate() {
            if row.get("@removed").is_some()
                || row["receivedDateTime"].is_null()
                || row["isRead"].is_null()
            {
                continue;
            }
            let id = required(row, "id")?;
            let key = marker(row, VERSION);
            let tag = marker(row, ETAG);
            if key.is_none() && tag.is_some() {
                self.etag_only += 1;
            }
            if let Some(v) = key.or(tag)
                && let Some(data) = store.graph_properties(fid, id, v)?
                && let Ok(props) = serde_json::from_str::<Vec<Value>>(&data)
            {
                row[PROPS] = Value::Array(props);
                self.hits += 1;
            } else {
                missing.push(i);
            }
        }
        Ok(missing)
    }

    pub(super) fn persist(&mut self, store: &Store, fid: i64) -> Result<()> {
        if self.persisted { return Ok(()); }
        let Some(rows) = &self.bulk else { return Ok(()); };
        let changed = store.prime_graph_properties(fid, rows.iter().filter_map(|(id, m)| {
            let marker = if self.etag_only > 0 { m.etag.as_ref().or(m.key.as_ref()) }
                else { m.key.as_ref().or(m.etag.as_ref()) }?;
            Some((id.as_str(),marker.as_str(),m.properties.as_str()))
        }))?;
        log::info!("Graph mail: saved bulk metadata for resume rows={changed}");
        self.persisted = true;
        Ok(())
    }

    // On cold baselines a paged, narrow projection is much cheaper than one
    // subrequest per message. Servers that reject it use the normal batch path.
    async fn prime(&mut self, graph: &Graph, folder: &str) -> Result<()> {
        let mut url = endpoint(&["mailFolders", folder, "messages"])?;
        url.query_pairs_mut()
            .append_pair("$select", "id,changeKey")
            .append_pair("$top", "250")
            .append_pair("$expand", EXTENDED);
        let mut bulk = HashMap::new();
        let mut pages = 0;
        let mut bytes = 0;
        let result = graph
            .visit_pages(url.into(), |rows| {
                pages += 1;
                for r in rows {
                    let key = marker(&r, VERSION);
                    let etag = marker(&r, ETAG);
                    if (key.is_some() || etag.is_some())
                        && let Some(props) = r[PROPS].as_array()
                    {
                        let id = required(&r, "id")?;
                        let properties = serde_json::to_string(props)?;
                        bytes += properties.len()
                            + id.len()
                            + key.map_or(0, str::len)
                            + etag.map_or(0, str::len);
                        if bytes > 48 * 1024 * 1024 || bulk.len() >= 100_000 {
                            return Ok(true);
                        }
                        bulk.insert(
                            id.to_owned(),
                            Metadata {
                                key: key.map(str::to_owned),
                                etag: etag.map(str::to_owned),
                                properties,
                            },
                        );
                    }
                }
                Ok(bulk.is_empty())
            })
            .await;
        if let Err(e) = result {
            match e.downcast_ref::<reqwest::StatusCode>().map(|s| s.as_u16()) {
                Some(400 | 405 | 501) => log::info!(
                    "Graph mail: metadata fallback; reason=collection expansion unsupported"
                ),
                _ => return Err(e),
            }
        }
        log::info!(
            "Graph mail: bulk metadata; reason=cold baseline pages={pages} versions={}",
            bulk.len()
        );
        self.bulk = Some(bulk);
        Ok(())
    }

    pub(super) async fn fetch(
        &mut self,
        graph: &Graph,
        folder: &str,
        entries: &mut [Value],
        mut want: Vec<usize>,
        fresh: bool,
    ) -> Result<()> {
        if fresh
            && self.bulk.is_none()
            && want
                .iter()
                .filter(|&&i| version(&entries[i]).is_some())
                .count()
                >= 40
        {
            self.prime(graph, folder).await?;
        }
        if let Some(bulk) = &self.bulk {
            want.retain(|&i| {
                let row = &mut entries[i];
                let Some(meta) = row["id"].as_str().and_then(|id| bulk.get(id)) else {
                    self.bulk_id_misses += 1;
                    return true;
                };
                if !same_version(row, meta.key.as_deref(), meta.etag.as_deref()) {
                    self.bulk_version_misses += 1;
                    return true;
                }
                if let Ok(props) = serde_json::from_str::<Vec<Value>>(&meta.properties) {
                    row[PROPS] = Value::Array(props);
                    self.bulk_hits += 1;
                    return false;
                }
                true
            });
        }
        let root = base();
        for chunk in want.chunks(20) {
            let mut urls = HashMap::new();
            let mut requests = Vec::new();
            for &i in chunk {
                let mut url = endpoint(&["messages", required(&entries[i], "id")?])?;
                url.query_pairs_mut()
                    .append_pair("$select", "id,changeKey")
                    .append_pair("$expand", EXTENDED);
                let relative = url
                    .as_str()
                    .strip_prefix(root.trim_end_matches('/'))
                    .context("Invalid Graph endpoint")?;
                requests.push(json!({"id":i.to_string(), "method":"GET", "url":relative,
                    "headers":{"Prefer":"IdType=\"ImmutableId\""}}));
                urls.insert(i, url);
            }
            self.reads += chunk.len();
            let batch = format!("{}/$batch", root.trim_end_matches('/'));
            let (_, reply) = graph
                .call(
                    Operation::ReadPost,
                    &batch,
                    Some(&json!({"requests":requests})),
                    None,
                )
                .await?;
            for r in reply["responses"].as_array().into_iter().flatten() {
                let Some(i) = r["id"].as_str().and_then(|s| s.parse::<usize>().ok()) else {
                    continue;
                };
                match r["status"].as_u64() {
                    Some(200) if urls.contains_key(&i) && r["body"]["id"] == entries[i]["id"] => {
                        urls.remove(&i);
                        attach(&mut entries[i], &r["body"]);
                    }
                    Some(404) => {
                        urls.remove(&i);
                    }
                    _ => {}
                }
            }
            // Transport installed the longest Retry-After across all subrequests.
            self.reads += urls.len();
            for (i, url) in urls {
                match graph.call(Operation::Get, url.as_str(), None, None).await {
                    Ok((_, v)) => attach(&mut entries[i], &v),
                    Err(e) if is_not_found(&e) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }
}

fn attach(row: &mut Value, response: &Value) {
    // An edit can race the delta page. Use the latest properties but do not
    // cache them under an older or unverifiable version.
    if !same_version(row, marker(response, VERSION), marker(response, ETAG)) {
        row[VERSION] = Value::Null;
        row[ETAG] = Value::Null;
    }
    row[PROPS] = response[PROPS].clone();
}

#[test]
fn compare_only_shared_graph_version_fields() {
    let legacy = json!({"@odata.etag": "tag"});
    let current = json!({"changeKey": "key", "@odata.etag": "tag"});
    let key_only = json!({"changeKey": "key"});
    assert!(same_version(&legacy, Some("key"), Some("tag")));
    assert!(same_version(&key_only, Some("key"), Some("tag")));
    assert!(same_version(&current, None, Some("tag")));
    assert!(!same_version(&current, Some("edited"), Some("tag")));
    assert!(!same_version(&current, Some("key"), Some("edited")));
    assert!(!same_version(&legacy, Some("tag"), None));
    assert!(!same_version(&key_only, None, Some("key")));
    assert!(!same_version(&json!({}), None, None));
    assert_eq!(
        version(&json!({"changeKey":"", "@odata.etag":"tag"})),
        Some("tag")
    );
}

#[test]
fn changed_or_unversioned_properties_cannot_poison_the_cache() {
    for key in [Value::Null, json!("old"), json!("current")] {
        let mut msg = json!({"changeKey":key});
        attach(
            &mut msg,
            &json!({"changeKey":"current","singleValueExtendedProperties":[]}),
        );
        assert_eq!(record(1, &msg).is_some(), key == "current");
    }
}
