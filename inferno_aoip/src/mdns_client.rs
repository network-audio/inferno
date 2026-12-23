use crate::{common::*, device_info::DeviceInfo};
use crate::protocol::flows_control::START_CODE;
use std::{
  collections::BTreeMap,
  error::Error,
  io,
  net::{Ipv4Addr, SocketAddr, SocketAddrV4},
  str::{self},
  sync::Arc,
  time::Duration,
};

use searchfire::{
  discovery::DiscoveryBuilder,
  dns::{
    op::DnsResponse,
    rr::{Name, RecordType},
  },
  net::{IpVersion, TargetInterface},
};

pub type TxtEntries = BTreeMap<String, String>;

#[derive(Debug)]
pub struct AdvertisedService {
  pub addr: SocketAddr,
  pub properties: TxtEntries,
}

#[derive(Debug, Clone)]
pub struct PointerToMulticast {
  pub tx_hostname: String,
  pub bundle_id: usize,
  pub channel_in_bundle: usize,
}

#[derive(Debug, Clone)]
pub struct AdvertisedBundle {
  pub tx_channels_per_flow: usize,
  pub tx_bundle_id: u16,
  pub bits_per_sample: u32,
  pub fpp: u16,
  pub min_rx_latency_ns: usize,
  pub media_addr: SocketAddr,
}

#[derive(Debug, Clone)]
pub struct AdvertisedChannel {
  pub addr: SocketAddr,
  pub tx_channels_per_flow: usize,
  pub tx_channel_id: u16,
  pub bits_per_sample: u32,
  pub dbcp1: u16,
  /// minimum Frames Per Packet supported by transmitter (Frame = single samples of all channels)
  pub fpp_min: u16,
  /// maximum Frames Per Packet supported by transmitter (Frame = single samples of all channels)
  pub fpp_max: u16,
  pub min_rx_latency_ns: usize,
  pub multicast: Option<PointerToMulticast>,
}

pub fn self_origin_from_self_info(self_info: &DeviceInfo) -> Vec<u8> {
  (hex::encode(self_info.factory_device_id) + "," + &self_info.process_id.to_string()).into()
}

pub struct MdnsClient {
  listen_ip: Ipv4Addr,
  self_origin: Vec<u8>,
  self_info: Arc<DeviceInfo>,
}

impl MdnsClient {
  pub fn new(self_info: Arc<DeviceInfo>) -> Self {
    Self {
      listen_ip: self_info.ip_address,
      self_origin: self_origin_from_self_info(&self_info),
      self_info,
    }
  }
  async fn do_single_query(
    &self,
    types: &[RecordType],
    fqdn: &Name,
    timeout: Duration,
  ) -> Result<DnsResponse, Box<dyn Error>> {
    DiscoveryBuilder::new()
      .interface_v4(TargetInterface::Specific(self.listen_ip))
      .loopback()
      .build(IpVersion::V4)
      .map_err(|e| Box::new(e))?
      .single_query(types, fqdn, timeout, |origin_addr, response| {
        let is_local = match origin_addr.ip() {
          std::net::IpAddr::V4(addr) => addr.is_loopback() || addr == self.listen_ip,
          _ => false,
        };
        if is_local {
          let response_origin_fqdn = Name::from_labels(["_inferno-response-origin", "local"]).unwrap();
          for rr in response.additionals() {
            if rr.name() == &response_origin_fqdn {
              if let Some(data) = rr.data() {
                if let Some(txt) = data.as_txt() {
                  if let Some(data) = txt.txt_data().get(0) {
                    if data.eq_ignore_ascii_case(&self.self_origin) {
                      debug!("got answer from self, ignoring this response");
                      return false;
                    } else {
                      debug!("got local answer from other instance, considering");
                      return true;
                    }
                  }
                }
              }
            }
          }
          true
        } else {
          true
        }
      })
      .await
      .map_err(|e| Box::new(e).into())
  }
  async fn a_record_exists_single_check(
    &self,
    fqdn_parts: &[&str],
    timeout: Duration,
  ) -> Result<bool, Box<dyn Error>> {
    let fqdn = Name::from_labels(fqdn_parts.iter().map(|&s| s.as_bytes())).map_err(|e| Box::new(e))?;
    match self.do_single_query(&[RecordType::A], &fqdn, timeout).await {
      Ok(response) => Ok(has_answer_for_name(response.answers(), &fqdn)),
      Err(_e) => Ok(false), // TODO: sometimes error may be other than timeout, handle that
    }
  }
  pub async fn a_record_exists(&self, fqdn_parts: &[&str]) -> Result<bool, Box<dyn Error>> {
    debug!("checking if A record exists: {fqdn_parts:?}");
    for _ in 0..3 {
      let r = self.a_record_exists_single_check(fqdn_parts, Duration::from_millis(400)).await?;
      if r {
        return Ok(r);
      };
    }
    Ok(false)
  }
  pub async fn is_multicast_ip_already_used(&self, addr: Ipv4Addr) -> Result<bool, Box<dyn Error>> {
    let octets = addr.octets();
    let name = [
      &octets[3].to_string(),
      &octets[2].to_string(),
      &octets[1].to_string(),
      &octets[0].to_string(),
      "in-addr",
      "local",
    ];
    self.a_record_exists(&name).await
  }

  pub async fn query(&self, fqdn_parts: &[&str]) -> Result<AdvertisedService, Box<dyn Error>> {
    debug!("resolving {fqdn_parts:?}");
    let fqdn = Name::from_labels(fqdn_parts.iter().map(|&s| s.as_bytes())).map_err(|e| Box::new(e))?;
    let response =
      self.do_single_query(&[RecordType::SRV, RecordType::TXT], &fqdn, Duration::from_secs(3)).await?;
    let mut target = None;
    let mut properties = BTreeMap::new();
    for record in response.answers() {
      if record.name().to_lowercase() != fqdn.to_lowercase() {
        continue;
      }
      if let Some(rdata) = record.data() {
        if let Some(srv) = rdata.as_srv() {
          target = Some((srv.target(), srv.port()));
        } else if let Some(txt) = rdata.as_txt() {
          for txtbytes in txt.txt_data().iter() {
            let s = str::from_utf8(txtbytes).map_err(Box::new)?;
            if let Some((key, value)) = s.split_once("=") {
              properties.insert(key.to_owned(), value.to_owned());
            }
          }
        }
      }
    }
    if let Some((name, port)) = target {
      for record in response.additionals() {
        if record.name().to_lowercase() != name.to_lowercase() {
          continue;
        }
        if let Some(rdata) = record.data() {
          if let Some(a) = rdata.as_a() {
            return Ok(AdvertisedService {
              addr: SocketAddr::new(std::net::IpAddr::V4(*a), port),
              properties,
            });
          }
        }
      }
      // if at this point we haven't returned from this method,
      // it means that additional A record wasn't contained in the response
      let a_response = self.do_single_query(&[RecordType::A], &name, Duration::from_secs(3)).await?;
      for record in a_response.answers() {
        if record.name().to_lowercase() != name.to_lowercase() {
          continue;
        }
        if let Some(rdata) = record.data() {
          if let Some(a) = rdata.as_a() {
            return Ok(AdvertisedService {
              addr: SocketAddr::new(std::net::IpAddr::V4(*a), port),
              properties,
            });
          }
        }
      }
    }
    return Err(Box::new(io::Error::from(io::ErrorKind::NotFound)));
  }

  fn parse_int_from_dict(dict: &BTreeMap<String, String>, key: &str) -> Result<usize, Box<dyn Error>> {
    match dict.get(key) {
      Some(s) => {
        let result =
          if s.starts_with("0x") { usize::from_str_radix(&s[2..], 16) } else { s.parse::<usize>() };
        match result {
          Ok(v) => Ok(v),
          Err(e) => {
            error!("unable to parse {key}={s}");
            return Err(Box::new(e));
          }
        }
      }
      None => {
        error!("{key} not found in dns response");
        return Err(Box::new(io::Error::from(io::ErrorKind::NotFound)));
      }
    }
  }

  /// Like `parse_int_from_dict`, but returns `Ok(None)` when the key is absent: older firmware
  /// doesn't advertise every key modern devices do. A present-but-unparseable value is still an error.
  fn parse_optional_int_from_dict(
    dict: &BTreeMap<String, String>,
    key: &str,
  ) -> Result<Option<usize>, Box<dyn Error>> {
    match dict.get(key) {
      None => Ok(None),
      Some(_) => Self::parse_int_from_dict(dict, key).map(Some),
    }
  }

  pub async fn query_chan(
    &self,
    tx_hostname: &str,
    tx_channel_name: &str,
  ) -> Result<AdvertisedChannel, Box<dyn Error>> {
    let full_name = format!("{}@{}", tx_channel_name, tx_hostname);
    let fqdn = [&full_name, "_netaudio-chan", "_udp", "local"];
    let result = self.query(&fqdn).await?;
    Self::advertised_channel(result.addr, tx_hostname, &result.properties)
  }

  /// Builds an `AdvertisedChannel` from a `_netaudio-chan` TXT record.
  ///
  /// Besides the keys modern firmware advertises, this accepts records from older firmware
  /// (e.g. Yamaha MY16-AUD2, `router_vers` 2.6.x; issue #60): a single `fpp` value instead of
  /// "max,min", and missing `dbcp1` / `latency_ns`.
  fn advertised_channel(
    addr: SocketAddr,
    tx_hostname: &str,
    properties: &TxtEntries,
  ) -> Result<AdvertisedChannel, Box<dyn Error>> {
    let parse_int = |key| -> Result<usize, Box<dyn Error>> { Self::parse_int_from_dict(properties, key) };
    let parse_optional_int = |key| -> Result<Option<usize>, Box<dyn Error>> {
      Self::parse_optional_int_from_dict(properties, key)
    };
    let mut multicast = None;
    for (key, value) in properties {
      if key.starts_with("b.") {
        multicast = Some(PointerToMulticast {
          tx_hostname: tx_hostname.to_owned(),
          bundle_id: match key[2..].parse::<usize>() {
            Ok(v) => v,
            Err(_e) => {
              error!("Unable to parse multicast bundle key {key}");
              break;
            }
          },
          channel_in_bundle: match value.parse::<usize>() {
            Ok(v) if v > 0 => v - 1,
            _ => {
              error!("Unable to parse multicast bundle value {value}");
              break;
            }
          },
        });
        break;
      }
    }
    let fpp = properties
      .get("fpp")
      .ok_or(Box::new(io::Error::from(io::ErrorKind::NotFound)))?;
    // Older firmware advertises a single fpp value instead of "max,min"; treat it as both.
    let (fpp_max, fpp_min) = match fpp.split_once(",") {
      Some((max, min)) => (max, min),
      None => (fpp.as_str(), fpp.as_str()),
    };
    Ok(AdvertisedChannel {
      addr,
      tx_channels_per_flow: parse_int("nchan")?,
      tx_channel_id: parse_int("id")? as u16,
      bits_per_sample: parse_int("enc").or_else(|_| parse_int("en"))? as u32,
      // Older firmware doesn't advertise dbcp1. Inferno forces its own flow-control start code
      // anyway (see protocol::flows_control::START_CODE), so this value only matters for the
      // "all channels from one server agree" check; defaulting to our own start code keeps that
      // check consistent.
      dbcp1: parse_optional_int("dbcp1")?.unwrap_or(START_CODE as usize) as u16,
      fpp_min: fpp_min.parse()?,
      fpp_max: fpp_max.parse()?,
      // Older firmware doesn't advertise latency_ns; 0 means "no minimum from the transmitter",
      // so the receiver's own latency setting applies (callers take max(advertised, own)).
      min_rx_latency_ns: parse_optional_int("latency_ns")?.unwrap_or(0),
      multicast,
    })
  }

  pub async fn query_bund(&self, full_name: &str) -> Result<AdvertisedBundle, Box<dyn Error>> {
    let fqdn = [full_name, "_netaudio-bund", "_udp", "local"];
    let result = self.query(&fqdn).await?;
    Self::advertised_bundle(&result.properties)
  }

  /// Builds an `AdvertisedBundle` from a `_netaudio-bund` TXT record. Like in channel records,
  /// `latency_ns` may be missing (older firmware).
  fn advertised_bundle(properties: &TxtEntries) -> Result<AdvertisedBundle, Box<dyn Error>> {
    let parse_int = |key| -> Result<usize, Box<dyn Error>> { Self::parse_int_from_dict(properties, key) };
    let ip = properties.get("a.0").ok_or(Box::new(io::Error::from(io::ErrorKind::NotFound)))?.parse()?;
    let port = properties.get("p.0").ok_or(Box::new(io::Error::from(io::ErrorKind::NotFound)))?.parse()?;
    let media_addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
    return Ok(AdvertisedBundle {
      tx_channels_per_flow: parse_int("nchan")?,
      tx_bundle_id: parse_int("id")? as u16,
      bits_per_sample: parse_int("enc").or_else(|_| parse_int("en"))? as u32,
      fpp: parse_int("fpp")? as u16,
      min_rx_latency_ns: Self::parse_optional_int_from_dict(properties, "latency_ns")?.unwrap_or(0),
      media_addr,
    });
  }
}

fn has_answer_for_name(records: &[searchfire::dns::rr::Record], fqdn: &Name) -> bool {
  records.iter().any(|record| record.name().to_lowercase() == fqdn.to_lowercase())
}

#[cfg(test)]
mod address_answer_tests {
  use super::*;
  #[test]
  fn unrelated_answers_do_not_reserve_an_address() {
    let queried = Name::from_ascii("wanted.local.").unwrap();
    let other = searchfire::dns::rr::Record::with(Name::from_ascii("other.local.").unwrap(), RecordType::A, 60);
    let matching = searchfire::dns::rr::Record::with(Name::from_ascii("WANTED.local.").unwrap(), RecordType::A, 60);
    assert!(!has_answer_for_name(&[], &queried));
    assert!(!has_answer_for_name(&[other], &queried));
    assert!(has_answer_for_name(&[matching], &queried));
  }
}

#[cfg(test)]
mod advertised_channel_tests {
  use super::*;

  fn txt(pairs: &[(&str, &str)]) -> TxtEntries {
    pairs.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())).collect()
  }

  fn addr() -> SocketAddr {
    "192.168.1.10:4455".parse().unwrap()
  }

  #[test]
  fn modern_record_parses_as_before() {
    // RedNet A16R, captured on the wire (Inferno-FPGA captures/netaudio_chan_A16R.txt)
    let props = txt(&[
      ("txtvers", "2"),
      ("dbcp", "0x1004"),
      ("dbcp1", "0x1200"),
      ("id", "1"),
      ("rate", "48000"),
      ("pcm", "3 4"),
      ("enc", "24"),
      ("en", "24"),
      ("latency_ns", "500000"),
      ("fpp", "8,2"),
      ("nchan", "64"),
      ("at2", ""),
    ]);
    let ch = MdnsClient::advertised_channel(addr(), "rednet-a16r", &props).unwrap();
    assert_eq!(ch.tx_channels_per_flow, 64);
    assert_eq!(ch.tx_channel_id, 1);
    assert_eq!(ch.bits_per_sample, 24);
    assert_eq!(ch.dbcp1, 0x1200);
    assert_eq!(ch.fpp_min, 2);
    assert_eq!(ch.fpp_max, 8);
    assert_eq!(ch.min_rx_latency_ns, 500_000);
    assert!(ch.multicast.is_none());
  }

  #[test]
  fn old_firmware_record_without_dbcp1_latency_or_comma_fpp() {
    // Yamaha MY16-AUD2 (router_vers 2.6.12b), issue #60: no dbcp1, no latency_ns, single fpp
    let props = txt(&[
      ("txtvers", "2"),
      ("dbcp", "0x1004"),
      ("id", "1"),
      ("rate", "48000"),
      ("enc", "24"),
      ("nchan", "8"),
      ("nred", "1"),
      ("fpp", "1"),
      ("default", ""),
    ]);
    let ch = MdnsClient::advertised_channel(addr(), "my16-aud2", &props).unwrap();
    assert_eq!(ch.tx_channels_per_flow, 8);
    assert_eq!(ch.bits_per_sample, 24);
    // default: Inferno's own flow-control start code (it forces this anyway)
    assert_eq!(ch.dbcp1, START_CODE);
    assert_eq!(ch.fpp_min, 1);
    assert_eq!(ch.fpp_max, 1);
    // 0 = no minimum from the transmitter; the receiver's own setting applies
    assert_eq!(ch.min_rx_latency_ns, 0);
  }

  #[test]
  fn bundle_key_is_parsed() {
    let props = txt(&[
      ("id", "1"),
      ("enc", "24"),
      ("nchan", "8"),
      ("fpp", "16,2"),
      ("latency_ns", "1000000"),
      ("b.32", "4"),
    ]);
    let ch = MdnsClient::advertised_channel(addr(), "dev", &props).unwrap();
    let m = ch.multicast.unwrap();
    assert_eq!(m.bundle_id, 32);
    assert_eq!(m.channel_in_bundle, 3); // the 4th channel of the bundle, zero-based
    assert_eq!(m.tx_hostname, "dev");
  }

  #[test]
  fn bundle_record_without_latency() {
    let mut props =
      txt(&[("id", "1"), ("enc", "24"), ("nchan", "8"), ("fpp", "16"), ("a.0", "239.255.1.2"), ("p.0", "4321")]);
    let bundle = MdnsClient::advertised_bundle(&props).unwrap();
    assert_eq!(bundle.min_rx_latency_ns, 0);
    assert_eq!(bundle.media_addr, "239.255.1.2:4321".parse().unwrap());
    props.insert("latency_ns".to_owned(), "1000000".to_owned());
    assert_eq!(MdnsClient::advertised_bundle(&props).unwrap().min_rx_latency_ns, 1_000_000);
  }

  #[test]
  fn missing_required_key_still_fails() {
    // fpp is required even on old firmware; without it there's nothing to request a flow with
    let props = txt(&[("id", "1"), ("enc", "24"), ("nchan", "8")]);
    assert!(MdnsClient::advertised_channel(addr(), "dev", &props).is_err());
  }

  #[test]
  fn present_but_unparseable_optional_key_still_fails() {
    let props = txt(&[
      ("id", "1"),
      ("enc", "24"),
      ("nchan", "8"),
      ("fpp", "8,2"),
      ("dbcp1", "not-a-number"),
    ]);
    assert!(MdnsClient::advertised_channel(addr(), "dev", &props).is_err());
  }
}
