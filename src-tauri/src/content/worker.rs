//! Reads documents in a process of their own.
//!
//! A damaged document can make a parser run for ever, take all memory or overflow its stack.
//! None of that can be stopped from inside a process, but a process can be ended. So Paperlight
//! starts itself a second time to do the reading, asks for one document after the other over
//! stdin and stdout, and ends that process when it gets stuck. It also goes away when there is
//! nothing left to read, and by itself when Paperlight ends, because its stdin closes then.

use std::io::{self, BufRead, BufReader, Write};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::extract::Extracted;
use crate::indexer::priority;

/// The argument that makes Paperlight read documents instead of opening its window.
pub const ARGUMENT: &str = "--read-documents";
/// Starts every line that is an answer: some parsers print remarks of their own.
const MARK: u8 = 1;
const READY: &[u8] = b"ready";
/// Parsers recurse into nested structures; this is what a program's main thread gets on Linux.
const STACK: usize = 8 * 1024 * 1024;

/// How long the process stays after Paperlight has ended.
const LINGER: Duration = Duration::from_secs(1);

type Answer = Result<Extracted, String>;

#[derive(Serialize, Deserialize)]
struct Request {
    path: String,
    ext: String,
}

/// The other side: answers requests with `read` until stdin closes.
pub fn serve(read: fn(&Path, &str) -> Answer) -> io::Result<()> {
    let (tx, rx) = mpsc::channel::<Request>();
    std::thread::Builder::new()
        .name("paperlight-read".into())
        .stack_size(STACK)
        .spawn(move || {
            priority::enter_background();
            let mut answered = answer(READY);
            while let (Ok(()), Ok(request)) = (&answered, rx.recv()) {
                let path = Path::new(&request.path);
                let result =
                    std::panic::catch_unwind(AssertUnwindSafe(|| read(path, &request.ext)))
                        .unwrap_or_else(|_| Err("the parser panicked".into()));
                answered = serde_json::to_vec(&result)
                    .map_err(io::Error::from)
                    .and_then(|json| answer(&json));
            }
        })?;
    // Waits here, so that the end of stdin ends the process even in the middle of a document.
    for line in io::stdin().lock().split(b'\n') {
        if let Ok(request) = serde_json::from_slice(&line?) {
            let _ = tx.send(request);
        }
    }
    // The Windows installer ends all of Paperlight one by one, and takes it for a failure when
    // one of them is gone before its turn.
    std::thread::sleep(LINGER);
    Ok(())
}

fn answer(text: &[u8]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(&[b'\n', MARK])?;
    out.write_all(text)?;
    out.write_all(b"\n")?;
    out.flush()
}

/// Reads documents through a process that is started when it is needed.
pub struct Reader {
    command: fn() -> io::Result<Command>,
    timeout: Duration,
    process: Option<Process>,
}

impl Reader {
    pub fn new(timeout: Duration) -> Self {
        Self {
            command: this_program,
            timeout,
            process: None,
        }
    }

    /// The outer error means that reading isn't possible at all right now, the inner one that
    /// this document can't be read.
    pub fn read(&mut self, path: &str, ext: &str) -> io::Result<Answer> {
        // A process that ended may have been ended from outside (Windows shutting down, someone
        // tidying up in the task manager), so the document gets a second chance.
        for _ in 0..2 {
            let mut process = match self.process.take() {
                Some(process) => process,
                None => Process::start((self.command)()?, self.timeout)?,
            };
            let asked = SystemTime::now();
            match process.ask(path, ext, self.timeout) {
                Ok(answer) => {
                    self.process = Some(process);
                    return Ok(answer);
                }
                // The computer slept meanwhile: that is not the document's fault either.
                Err(RecvTimeoutError::Timeout)
                    if asked.elapsed().is_ok_and(|t| t > self.timeout * 2) => {}
                Err(RecvTimeoutError::Timeout) => return Ok(Err("took too long".into())),
                Err(RecvTimeoutError::Disconnected) => {}
            }
        }
        Ok(Err("could not be read in two attempts".into()))
    }

    /// Ends the process until there is something to read again.
    pub fn rest(&mut self) {
        self.process = None;
    }
}

struct Process {
    child: Child,
    stdin: Option<ChildStdin>,
    answers: Receiver<Vec<u8>>,
}

impl Process {
    fn start(mut command: Command, timeout: Duration) -> io::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let (tx, answers) = mpsc::channel();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let process = Self {
            child,
            stdin,
            answers,
        };
        let stdout = stdout.ok_or_else(|| io::Error::other("no stdout"))?;
        std::thread::Builder::new()
            .name("paperlight-answers".into())
            .spawn(move || {
                for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
                    if line.first() == Some(&MARK) && tx.send(line[1..].to_vec()).is_err() {
                        return;
                    }
                }
            })?;
        // One that can't even start must not make every document look broken.
        match process.answers.recv_timeout(timeout) {
            Ok(line) if line == READY => Ok(process),
            _ => Err(io::Error::other("the reading process did not start")),
        }
    }

    fn ask(
        &mut self,
        path: &str,
        ext: &str,
        timeout: Duration,
    ) -> Result<Answer, RecvTimeoutError> {
        let request = Request {
            path: path.into(),
            ext: ext.into(),
        };
        let sent = serde_json::to_vec(&request)
            .map_err(io::Error::from)
            .and_then(|mut line| {
                line.push(b'\n');
                let stdin = self.stdin.as_mut();
                stdin.map_or(Ok(()), |stdin| stdin.write_all(&line))
            });
        if sent.is_err() {
            return Err(RecvTimeoutError::Disconnected);
        }
        let line = self.answers.recv_timeout(timeout)?;
        Ok(serde_json::from_slice(&line).unwrap_or_else(|e| Err(e.to_string())))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        // Usually gone at once, but one that waits for a dead network drive can take for ever.
        for _ in 0..20 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn this_program() -> io::Result<Command> {
    // On Linux this still works after an update has replaced the file of the running program.
    let program = if cfg!(target_os = "linux") {
        "/proc/self/exe".into()
    } else {
        std::env::current_exe()?
    };
    let mut command = Command::new(program);
    command.arg(ARGUMENT);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Not a test: the process the tests below talk to, with a parser that misbehaves on demand.
    #[test]
    #[ignore]
    fn misbehaving_process() {
        serve(|path, ext| match ext {
            "hang" => loop {
                std::thread::sleep(Duration::from_secs(1));
            },
            "crash" => std::process::abort(),
            "panic" => panic!("on purpose"),
            "chatty" => {
                print!("a remark without an end");
                Ok(Extracted::Text("line one\nline two \u{1}".into()))
            }
            _ => Ok(Extracted::Text(path.to_string_lossy().into_owned())),
        })
        .unwrap();
    }

    fn reader() -> Reader {
        Reader {
            command: || {
                let mut command = Command::new(std::env::current_exe()?);
                command.args([
                    "content::worker::tests::misbehaving_process",
                    "--exact",
                    "--ignored",
                    "--nocapture",
                ]);
                Ok(command)
            },
            timeout: Duration::from_secs(6),
            process: None,
        }
    }

    fn text(answer: io::Result<Answer>) -> String {
        match answer.unwrap() {
            Ok(Extracted::Text(text)) => text,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reads_on_after_whatever_a_document_does() {
        let mut reader = reader();
        assert_eq!(text(reader.read("Grüße.pdf", "pdf")), "Grüße.pdf");
        let first = reader.process.as_ref().unwrap().child.id();
        assert!(reader.read("a", "panic").unwrap().is_err());
        assert_eq!(text(reader.read("a", "chatty")), "line one\nline two \u{1}");
        assert_eq!(reader.process.as_ref().unwrap().child.id(), first);

        assert!(reader.read("a", "crash").unwrap().is_err());
        assert_eq!(text(reader.read("b", "pdf")), "b");

        // Stuck: given up on in time, and the process is gone.
        let started = Instant::now();
        assert!(reader.read("a", "hang").unwrap().is_err());
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(reader.process.is_none());
        assert_eq!(text(reader.read("c", "pdf")), "c");
    }

    #[test]
    fn ends_with_paperlight_even_while_stuck() {
        let mut process =
            Process::start((reader().command)().unwrap(), Duration::from_secs(20)).unwrap();
        let asked = process.ask("a", "hang", Duration::from_millis(200));
        assert!(matches!(asked, Err(RecvTimeoutError::Timeout)));
        // What happens to its stdin when Paperlight ends, however it ends.
        process.stdin = None;
        let ended = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            process.child.try_wait().unwrap().is_some()
        });
        assert!(ended);
    }

    #[test]
    fn a_process_that_does_not_start_blames_no_document() {
        let mut reader = Reader {
            command: || Ok(Command::new("no-such-program")),
            ..reader()
        };
        assert!(reader.read("a", "pdf").is_err());
    }
}
