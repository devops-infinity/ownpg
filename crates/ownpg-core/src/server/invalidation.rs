use rmcp::RoleServer;
use rmcp::service::{Peer, SubscriptionSendError, SubscriptionSink};

use super::{Server, notify_older_peer, same_peer};

impl Server {
    pub(super) async fn invalidate_resources(
        &self,
        relations: &[String],
        older_peer: Option<Peer<RoleServer>>,
        is_full_invalidation: bool,
    ) {
        let scoped = self.context.settings().schema.value.clone();
        let table_prefix = format!("{}/", self.schema_resource_uri());
        let mut resource_uris = vec![self.schema_resource_uri()];
        for relation in relations {
            let (schema, name) = relation
                .split_once('.')
                .map_or((scoped.as_str(), relation.as_str()), |(schema, name)| {
                    (schema, name)
                });
            if schema == scoped {
                resource_uris.push(self.table_resource_uri(name));
            }
        }
        let sinks: Vec<SubscriptionSink> = self
            .sinks
            .lock()
            .map(|sinks| sinks.clone())
            .unwrap_or_default();
        let mut closed_sinks = Vec::new();
        for sink in &sinks {
            let accepted = sink.accepted();
            let subscribed_tables: Vec<String> = if is_full_invalidation {
                accepted
                    .resource_subscriptions
                    .iter()
                    .flatten()
                    .filter(|uri| uri.starts_with(&table_prefix))
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            let matched_uris: Vec<&String> = resource_uris
                .iter()
                .filter(|uri| {
                    accepted
                        .resource_subscriptions
                        .as_ref()
                        .is_some_and(|subscribed| subscribed.contains(uri))
                })
                .chain(subscribed_tables.iter())
                .collect();
            let mut is_closed = false;
            for uri in matched_uris {
                match sink.notify_resource_updated(uri.clone()).await {
                    Ok(()) => {}
                    Err(SubscriptionSendError::SubscriptionClosed) => {
                        is_closed = true;
                        break;
                    }
                    Err(error) => {
                        tracing::debug!(%error, uri, "a resource update was not delivered");
                    }
                }
            }
            if !is_closed && accepted.resources_list_changed == Some(true) {
                match sink.notify_resource_list_changed().await {
                    Ok(()) | Err(SubscriptionSendError::NotificationNotAccepted(_)) => {}
                    Err(SubscriptionSendError::SubscriptionClosed) => is_closed = true,
                    Err(error) => {
                        tracing::debug!(%error, "a resource list change was not delivered");
                    }
                }
            }
            if is_closed {
                closed_sinks.push(sink.id().clone());
            }
        }
        if !closed_sinks.is_empty()
            && let Ok(mut held) = self.sinks.lock()
        {
            held.retain(|sink| !closed_sinks.contains(sink.id()));
        }
        if let Some(peer) = &older_peer {
            for uri in resource_uris.iter().skip(1) {
                notify_older_peer(peer, uri).await;
            }
            if let Err(error) = peer.notify_resource_list_changed().await {
                tracing::debug!(%error, "a resource list change was not delivered");
            }
        }
        let subscriptions: Vec<(Peer<RoleServer>, String)> = match self.older_subscriptions.lock() {
            Ok(mut held) => {
                held.retain(|(peer, _)| !peer.is_transport_closed());
                held.iter()
                    .filter(|(peer, uri)| {
                        resource_uris.contains(uri)
                            && !older_peer
                                .as_ref()
                                .is_some_and(|caller| same_peer(caller, peer))
                    })
                    .cloned()
                    .collect()
            }
            Err(_) => Vec::new(),
        };
        for (peer, uri) in &subscriptions {
            notify_older_peer(peer, uri).await;
        }
    }
}
