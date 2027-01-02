use crate::{OUTBOUND, READ, ToolSet, error, json_result};
use schemars::JsonSchema;
use serde::Deserialize;
use std::{collections::HashSet, time::Duration};

#[derive(Deserialize, JsonSchema)]
struct DnsArgs {
    name: String,
}

#[derive(Deserialize, JsonSchema)]
struct PortArgs {
    host: String,
    port: u16,
}

pub(crate) fn register(set: &mut ToolSet) {
    set.add(
        "net_dns_lookup",
        "Resolve a hostname to IP addresses.",
        READ,
        |args: DnsArgs| async move {
            let addresses = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((args.name.as_str(), 0)),
            )
            .await
            .map_err(error)?
            .map_err(error)?;
            let mut seen = HashSet::new();
            json_result(
                addresses
                    .map(|addr| addr.ip())
                    .filter(|ip| seen.insert(*ip))
                    .collect::<Vec<_>>(),
            )
        },
    );
    set.add(
        "net_test_port",
        "Test a single TCP port with a five-second timeout.",
        OUTBOUND,
        |args: PortArgs| async move {
            if args.port == 0 {
                return Err("Port must be 1–65535.".into());
            }
            tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::TcpStream::connect((args.host.as_str(), args.port)),
            )
            .await
            .map_err(error)?
            .map_err(error)?;
            Ok(format!(
                "TCP connection succeeded: {}:{}.",
                args.host, args.port
            ))
        },
    );
}
