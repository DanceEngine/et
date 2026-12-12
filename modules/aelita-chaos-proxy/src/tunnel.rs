//! CONNECT 只转发 TCP 字节，TLS 的握手、验证和解密始终留给客户端与源站。

use std::io;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use futures_util::StreamExt;
use hyper::upgrade::{self, OnUpgrade};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::io::{AsyncWriteExt, copy, copy_bidirectional, split};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_util::io::ReaderStream;

use crate::config::Direction;
use crate::network::{self, Link};
use crate::stream::{self, Transform};

pub struct Tunnel {
    downstream: OnUpgrade,
    upstream: TcpStream,
}

/// 成功连到目标后才给客户端发出 200，失败直接返回网关错误。
pub async fn connect(request: Request, limit: Option<Duration>) -> Result<Tunnel, StatusCode> {
    let authority = request.uri().authority().ok_or(StatusCode::BAD_REQUEST)?;
    let port = authority.port_u16().ok_or(StatusCode::BAD_REQUEST)?;
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let dial = TcpStream::connect((host, port));
    let result = match limit {
        Some(limit) => timeout(limit, dial).await.map_err(|elapsed| {
            eprintln!("隧道建连超时 {elapsed}");
            StatusCode::GATEWAY_TIMEOUT
        })?,
        None => dial.await,
    };
    let upstream = result.map_err(|error| {
        eprintln!("隧道建连失败 {error}");
        StatusCode::BAD_GATEWAY
    })?;
    Ok(Tunnel {
        downstream: upgrade::on(request),
        upstream,
    })
}

pub async fn relay(tunnel: Tunnel, id: u64, transform: Option<Transform>, link: Option<Link>) {
    let mut client = match tunnel.downstream.await {
        Ok(connection) => TokioIo::new(connection),
        Err(error) => {
            eprintln!("隧道 {id} 升级失败 {error}");
            return;
        }
    };
    let mut server = tunnel.upstream;
    let result = match (transform, link) {
        (None, None) => copy_bidirectional(&mut client, &mut server)
            .await
            .map(|(_, down)| down),
        (Some(_), _) | (None, Some(_)) => {
            let (mut client_read, mut client_write) = split(client);
            let (server_read, mut server_write) = server.into_split();
            let upload = async {
                match link {
                    Some(link) => {
                        let bytes = Body::from_stream(ReaderStream::new(client_read));
                        let mut input =
                            network::shape(bytes, id, link, Direction::Upload).into_data_stream();
                        while let Some(chunk) = input.next().await {
                            server_write
                                .write_all(&chunk.map_err(io::Error::other)?)
                                .await?;
                        }
                    }
                    None => {
                        copy(&mut client_read, &mut server_write).await?;
                    }
                }
                server_write.shutdown().await
            };
            let download = async {
                let bytes = Body::from_stream(ReaderStream::new(server_read));
                let bytes = match link {
                    Some(link) => network::shape(bytes, id, link, Direction::Download),
                    None => bytes,
                };
                let mut stream = match transform {
                    Some(effect) => stream::transform(id, bytes, effect),
                    None => bytes,
                }
                .into_data_stream();
                let mut sent = 0;
                while let Some(data) = stream.next().await {
                    let chunk = data.map_err(io::Error::other)?;
                    client_write.write_all(&chunk).await?;
                    sent += chunk.len() as u64;
                }
                client_write.shutdown().await?;
                Ok(sent)
            };
            // 客户端半关闭写端后仍能收到响应。下行被故障切断时同时释放上行。
            tokio::pin!(download);
            tokio::select! {
                result = &mut download => result,
                result = upload => match result {
                    Ok(()) => download.await,
                    Err(error) => Err(error),
                },
            }
        }
    };
    match result {
        Ok(bytes) => println!("{}", json!({"event":"tunnel_end","id":id,"bytes":bytes})),
        Err(error) => eprintln!("隧道 {id} 终止 {error}"),
    }
}
