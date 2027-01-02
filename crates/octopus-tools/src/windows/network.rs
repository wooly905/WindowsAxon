use crate::{NoArgs, READ, ToolResult, ToolSet, error, json_result};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use std::{
    mem::size_of,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};
use windows::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, ERROR_SUCCESS, HANDLE},
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_INCLUDE_GATEWAYS, GetAdaptersAddresses, ICMP_ECHO_REPLY, ICMPV6_ECHO_REPLY_LH,
            IP_ADAPTER_ADDRESSES_LH, Icmp6CreateFile, Icmp6SendEcho2, IcmpCloseHandle,
            IcmpCreateFile, IcmpSendEcho,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, IN6_ADDR, IN6_ADDR_0, SOCKADDR_IN, SOCKADDR_IN6,
        SOCKADDR_IN6_0, SOCKET_ADDRESS,
    },
};

#[derive(Deserialize, JsonSchema)]
struct HostArg {
    host: String,
}

pub(super) fn register(set: &mut ToolSet) {
    set.sync(
        "net_get_config",
        "Read active adapters, IP addresses, gateways, and DNS servers.",
        READ,
        |_: NoArgs| adapters(),
    );
    set.add(
        "net_ping",
        "Send one ICMP echo to a hostname or IP address with a three-second timeout.",
        READ,
        |args: HostArg| async move {
            let address = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::net::lookup_host((args.host.as_str(), 0)),
            )
            .await
            .map_err(error)?
            .map_err(error)?
            .next()
            .ok_or("Host did not resolve to an IP address.")?;
            tokio::task::spawn_blocking(move || ping(address))
                .await
                .map_err(error)?
        },
    );
}

fn addresses<T>(
    mut entry: *const T,
    fields: impl Fn(&T) -> (*const T, SOCKET_ADDRESS),
) -> Vec<String> {
    let mut addresses = Vec::new();
    // GetAdaptersAddresses provides all linked records in its caller-owned buffer.
    while let Some(item) = unsafe { entry.as_ref() } {
        let (next, address) = fields(item);
        if let Some(address) = address_text(address) {
            addresses.push(address);
        }
        entry = next;
    }
    addresses
}

fn address_text(address: SOCKET_ADDRESS) -> Option<String> {
    let length = usize::try_from(address.iSockaddrLength).ok()?;
    if address.lpSockaddr.is_null() || length < size_of::<u16>() {
        return None;
    }
    unsafe {
        match (*address.lpSockaddr).sa_family {
            AF_INET if length >= size_of::<SOCKADDR_IN>() => {
                let ip = (*address.lpSockaddr.cast::<SOCKADDR_IN>())
                    .sin_addr
                    .S_un
                    .S_addr
                    .to_ne_bytes();
                Some(Ipv4Addr::from(ip).to_string())
            }
            AF_INET6 if length >= size_of::<SOCKADDR_IN6>() => {
                let ip = &*address.lpSockaddr.cast::<SOCKADDR_IN6>();
                let text = Ipv6Addr::from(ip.sin6_addr.u.Byte).to_string();
                let scope = ip.Anonymous.sin6_scope_id;
                Some(if scope == 0 {
                    text
                } else {
                    format!("{text}%{scope}")
                })
            }
            _ => None,
        }
    }
}

fn adapters() -> ToolResult {
    let mut length = 15_000u32;
    for _ in 0..3 {
        if length > 4 * 1024 * 1024 {
            return Err("Network configuration is too large.".into());
        }
        let mut buffer = vec![0u64; (length as usize).div_ceil(size_of::<u64>())];
        let pointer = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let status = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC.0.into(),
                GAA_FLAG_INCLUDE_GATEWAYS,
                None,
                Some(pointer),
                &mut length,
            )
        };
        match status {
            s if s == ERROR_NO_DATA.0 => return Ok("[]".into()),
            s if s == ERROR_BUFFER_OVERFLOW.0 => continue,
            s if s != ERROR_SUCCESS.0 => return Err(error(windows::core::HRESULT::from_win32(s))),
            _ => {}
        }
        let mut rows = Vec::new();
        let mut current = pointer;
        while let Some(adapter) = unsafe { current.as_ref() } {
            current = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp {
                continue;
            }
            rows.push(json!({
                "Name": unsafe { adapter.FriendlyName.to_string() }.map_err(error)?,
                "Addresses": addresses(adapter.FirstUnicastAddress, |item| (item.Next, item.Address)),
                "Gateway": addresses(adapter.FirstGatewayAddress, |item| (item.Next, item.Address)),
                "DNS": addresses(adapter.FirstDnsServerAddress, |item| (item.Next, item.Address))
            }));
        }
        return json_result(rows);
    }
    Err("Network adapters changed while they were read.".into())
}

struct IcmpHandle(HANDLE);

impl Drop for IcmpHandle {
    fn drop(&mut self) {
        let _ = unsafe { IcmpCloseHandle(self.0) };
    }
}

fn ping(address: SocketAddr) -> ToolResult {
    let mut reply = [0u64; 32];
    let reply_size = size_of::<[u64; 32]>() as u32;
    let output = reply.as_mut_ptr().cast();
    let request = [0u8; 32];
    let input = request.as_ptr().cast();
    let size = request.len() as u16;
    let (status, host, elapsed) = unsafe {
        match address {
            SocketAddr::V4(target) => {
                let handle = IcmpHandle(IcmpCreateFile().map_err(error)?);
                if IcmpSendEcho(
                    handle.0,
                    u32::from_ne_bytes(target.ip().octets()),
                    input,
                    size,
                    None,
                    output,
                    reply_size,
                    3000,
                ) == 0
                {
                    (last_error(), None, 0)
                } else {
                    let reply: ICMP_ECHO_REPLY = output.cast::<ICMP_ECHO_REPLY>().read();
                    (
                        reply.Status,
                        Some(Ipv4Addr::from(reply.Address.to_ne_bytes()).to_string()),
                        reply.RoundTripTime,
                    )
                }
            }
            SocketAddr::V6(target) => {
                let handle = IcmpHandle(Icmp6CreateFile().map_err(error)?);
                let source = SOCKADDR_IN6 {
                    sin6_family: AF_INET6,
                    ..SOCKADDR_IN6::default()
                };
                let destination = SOCKADDR_IN6 {
                    sin6_family: AF_INET6,
                    sin6_addr: IN6_ADDR {
                        u: IN6_ADDR_0 {
                            Byte: target.ip().octets(),
                        },
                    },
                    Anonymous: SOCKADDR_IN6_0 {
                        sin6_scope_id: target.scope_id(),
                    },
                    ..SOCKADDR_IN6::default()
                };
                if Icmp6SendEcho2(
                    handle.0,
                    None,
                    None,
                    None,
                    &source,
                    &destination,
                    input,
                    size,
                    None,
                    output,
                    reply_size,
                    3000,
                ) == 0
                {
                    (last_error(), None, 0)
                } else {
                    let reply: ICMPV6_ECHO_REPLY_LH = output.cast::<ICMPV6_ECHO_REPLY_LH>().read();
                    (
                        reply.Status,
                        Some(target.ip().to_string()),
                        reply.RoundTripTime,
                    )
                }
            }
        }
    };
    let name = match status {
        0 => "Success",
        11002 => "DestinationNetworkUnreachable",
        11003 => "DestinationHostUnreachable",
        11004 => "DestinationProtocolUnreachable",
        11005 => "DestinationPortUnreachable",
        11009 => "PacketTooBig",
        11010 => "TimedOut",
        11013 => "TtlExpired",
        11014 => "TtlReassemblyTimeExceeded",
        11050 => "Unknown",
        _ => return Err(format!("ICMP request failed with status {status}.")),
    };
    json_result(json!({"Status": name, "Address": host, "RoundtripTime": elapsed}))
}

fn last_error() -> u32 {
    unsafe { windows::Win32::Foundation::GetLastError() }.0
}
