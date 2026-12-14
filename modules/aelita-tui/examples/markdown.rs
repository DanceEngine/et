//! 直接浏览真实 Markdown 文件。输入另一条本地路径即可继续打开文件，Ctrl+Q 退出。

use aelita_tui::{
    Options, Ui,
    markdown::Syntect,
    protocol::{Command, Event, Message, MessageId, MessageState, Role},
    run,
};
use std::{env, error::Error, fs, io, path::PathBuf};
use tokio::sync::mpsc;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// 文件路径同时是块标识，再次打开同一文件时刷新原块。
fn read_file(path: PathBuf) -> Result<Message> {
    let text = fs::read_to_string(&path)?;
    Ok(Message {
        id: MessageId(path.canonicalize()?.display().to_string()),
        role: Role::Assistant,
        text,
        state: MessageState::Complete,
    })
}

async fn browse(events: mpsc::Sender<Event>, mut commands: mpsc::Receiver<Command>) -> Result<()> {
    while let Some(command) = commands.recv().await {
        match command {
            Command::Exit => break,
            Command::Submit(path) => {
                let message = match read_file(PathBuf::from(&path)) {
                    Ok(message) => message,
                    Err(error) => Message {
                        id: MessageId(path),
                        role: Role::Error,
                        text: error.to_string(),
                        state: MessageState::Complete,
                    },
                };
                events.send(Event::Message(message)).await?;
                events
                    .send(Event::Activity(aelita_tui::protocol::Activity::Idle))
                    .await?;
            }
            Command::Execute(_)
            | Command::Background(_)
            | Command::Stop(_)
            | Command::Interrupt
            | Command::Respond(_)
            | Command::Invoke(_) => {
                return Err(io::Error::other("文件浏览器没有待处理的操作或交互请求").into());
            }
        }
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let path = env::args_os()
        .nth(1)
        .ok_or_else(|| io::Error::other("请传入 Markdown 文件路径"))?;
    let message = read_file(path.into())?;
    let mut ui = Ui::new(Options {
        syntax: Some(Syntect::tokyo_night()?),
        ..Options::default()
    });
    ui.apply(Event::Title("输入文件路径打开文档".to_owned()))?;
    ui.apply(Event::Message(message))?;
    let (events, input) = mpsc::channel(8);
    let (output, commands) = mpsc::channel(8);
    let terminal = async {
        run(&mut ui, input, output)
            .await
            .map_err(Box::<dyn Error>::from)
    };
    tokio::try_join!(terminal, browse(events, commands))?;
    Ok(())
}
