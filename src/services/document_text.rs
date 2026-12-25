// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    ffi::OsStr,
    io::{Read, Write},
    process::{ExitStatus, Stdio},
    sync::OnceLock,
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Semaphore,
};

use crate::services::{
    child_limits::{ChildLimits, child_permits},
    spreadsheet_text::spreadsheet_text,
};

const BEGIN: &[u8] = b"\x01DOCUMENT-TEXT-BEGIN\n";
const END: &[u8] = b"\n\x01DOCUMENT-TEXT-END\n";
const TIMEOUT: Duration = Duration::from_secs(60);
// Uploads wait in memory for a free child, so they do not wait without end.
const QUEUE_LIMIT: Duration = Duration::from_secs(60);
const MAX_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
// A compressed page or sheet can unpack to gigabytes. Valid files up to the default upload limit
// parse in under 270 MiB.
const MAX_CHILD_MEMORY: u64 = 384 * 1024 * 1024;
const MAX_CONCURRENT_CHILDREN: u64 = 4;
const CHILD_LIMITS: ChildLimits = ChildLimits {
    address_space_bytes: MAX_CHILD_MEMORY,
    cpu_seconds: TIMEOUT.as_secs(),
    open_files: 16,
};

#[derive(Clone, Copy, Debug)]
pub enum DocumentKind {
    Pdf,
    Spreadsheet,
}

impl DocumentKind {
    const ALL: [Self; 2] = [Self::Pdf, Self::Spreadsheet];

    fn child_flag(self) -> &'static str {
        match self {
            Self::Pdf => "--extract-pdf-text",
            Self::Spreadsheet => "--extract-spreadsheet-text",
        }
    }

    fn from_child_flag(flag: &OsStr) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| flag == kind.child_flag())
    }

    fn text(self, bytes: &[u8]) -> Option<String> {
        match self {
            Self::Pdf => pdf_extract::extract_text_from_mem(bytes).ok(),
            Self::Spreadsheet => spreadsheet_text(bytes).ok(),
        }
    }
}

#[derive(Debug)]
pub enum DocumentTextFailure {
    Busy,
    Io(std::io::Error),
    TimedOut,
    TooLarge,
    Exited(ExitStatus),
    Unframed,
}

pub fn requested_child() -> Option<DocumentKind> {
    DocumentKind::from_child_flag(&std::env::args_os().nth(1)?)
}

// pdf-extract recurses through page parents and form XObjects without cycle checks, so a crafted
// file overflows the stack and aborts the process; that can't be caught, so it only runs here.
// calamine lays a sheet out as a full grid, so two far-apart cells in a 1 KB file take gigabytes.
pub fn child_main(kind: DocumentKind) -> ! {
    let mut bytes = Vec::new();
    if std::io::stdin().read_to_end(&mut bytes).is_err() {
        std::process::exit(2);
    }
    let Some(text) = kind.text(&bytes) else {
        std::process::exit(3);
    };
    let mut out = std::io::stdout().lock();
    let written = out
        .write_all(BEGIN)
        .and_then(|_| out.write_all(text.as_bytes()))
        .and_then(|_| out.write_all(END))
        .and_then(|_| out.flush());
    std::process::exit(if written.is_ok() { 0 } else { 2 })
}

fn permits() -> &'static Semaphore {
    static PERMITS: OnceLock<Semaphore> = OnceLock::new();
    PERMITS.get_or_init(|| child_permits(MAX_CHILD_MEMORY, MAX_CONCURRENT_CHILDREN))
}

pub async fn extract(kind: DocumentKind, bytes: &[u8]) -> Result<String, DocumentTextFailure> {
    let program = std::env::current_exe().map_err(DocumentTextFailure::Io)?;
    let mut command = Command::new(program);
    command.arg(kind.child_flag()).env_clear();
    run(command, bytes).await
}

async fn run(mut command: Command, bytes: &[u8]) -> Result<String, DocumentTextFailure> {
    let Ok(Ok(_permit)) = tokio::time::timeout(QUEUE_LIMIT, permits().acquire()).await else {
        return Err(DocumentTextFailure::Busy);
    };
    CHILD_LIMITS.apply_to(&mut command);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(DocumentTextFailure::Io)?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(DocumentTextFailure::Io(std::io::Error::other(
            "child pipes missing",
        )));
    };
    let exchange = async {
        let write = async move {
            // A child that dies early closes its stdin; its exit status reports why.
            let _ = stdin.write_all(bytes).await;
        };
        let mut output = Vec::new();
        let mut limited = stdout.take(MAX_OUTPUT_BYTES);
        let read = limited.read_to_end(&mut output);
        let ((), read) = tokio::join!(write, read);
        read.map_err(DocumentTextFailure::Io)?;
        if output.len() as u64 >= MAX_OUTPUT_BYTES {
            return Err(DocumentTextFailure::TooLarge);
        }
        let status = child.wait().await.map_err(DocumentTextFailure::Io)?;
        Ok((status, output))
    };
    let (status, output) = tokio::time::timeout(TIMEOUT, exchange)
        .await
        .map_err(|_| DocumentTextFailure::TimedOut)??;
    if !status.success() {
        return Err(DocumentTextFailure::Exited(status));
    }
    framed_text(&output).ok_or(DocumentTextFailure::Unframed)
}

fn framed_text(output: &[u8]) -> Option<String> {
    let start = output
        .windows(BEGIN.len())
        .position(|window| window == BEGIN)?
        + BEGIN.len();
    let end = output
        .windows(END.len())
        .rposition(|window| window == END)?;
    (end >= start).then(|| String::from_utf8_lossy(&output[start..end]).into_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::unix::process::ExitStatusExt;

    use flate2::{Compression, write::ZlibEncoder};

    use super::*;

    const CHILD_ENV: &str = "GRENGIN_DOCUMENT_TEXT_TEST_CHILD";
    const PAGE: &str =
        "<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>";
    const FONT: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";

    #[test]
    #[ignore = "entry point of the child process the tests below start"]
    fn child_entry() {
        if let Some(kind) =
            std::env::var_os(CHILD_ENV).and_then(|flag| DocumentKind::from_child_flag(&flag))
        {
            child_main(kind);
        }
    }

    fn test_command(kind: DocumentKind) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([
                "services::document_text::tests::child_entry",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env(CHILD_ENV, kind.child_flag());
        command
    }

    pub(crate) async fn read_in_child(
        kind: DocumentKind,
        bytes: &[u8],
    ) -> Result<String, DocumentTextFailure> {
        run(test_command(kind), bytes).await
    }

    #[test]
    fn only_the_reader_flags_start_a_reader() {
        for kind in DocumentKind::ALL {
            let found = DocumentKind::from_child_flag(kind.child_flag().as_ref());
            assert_eq!(found.map(DocumentKind::child_flag), Some(kind.child_flag()));
        }
        assert!(DocumentKind::from_child_flag("--help".as_ref()).is_none());
    }

    fn stream(content: &str, dictionary: &str) -> String {
        format!(
            "<< {dictionary} /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        )
    }

    fn pdf(objects: &[String]) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n{object}\nendobj\n", index + 1).bytes());
        }
        finish_pdf(&mut out, &offsets);
        out
    }

    fn finish_pdf(out: &mut Vec<u8>, offsets: &[usize]) {
        let xref = out.len();
        let size = offsets.len() + 1;
        out.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
        for offset in offsets {
            out.extend(format!("{offset:010} 00000 n \n").bytes());
        }
        out.extend(
            format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").bytes(),
        );
    }

    fn one_page(pages: &str, page: &str, extra: &[String]) -> Vec<u8> {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            pages.to_string(),
            page.to_string(),
            stream("BT /F1 12 Tf 72 712 Td (Hello world) Tj ET", ""),
            FONT.to_string(),
        ];
        objects.extend_from_slice(extra);
        pdf(&objects)
    }

    #[tokio::test]
    async fn a_readable_pdf_is_extracted_in_the_child() {
        let file = one_page(
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>",
            PAGE,
            &[],
        );
        let text = run(test_command(DocumentKind::Pdf), &file)
            .await
            .expect("text");
        assert!(text.contains("Hello world"), "{text:?}");
    }

    #[tokio::test]
    async fn a_page_tree_that_loops_only_ends_the_child() {
        let file = one_page(
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /Parent 2 0 R >>",
            PAGE,
            &[],
        );
        let failure = run(test_command(DocumentKind::Pdf), &file)
            .await
            .expect_err("refused");
        assert!(
            matches!(failure, DocumentTextFailure::Exited(_)),
            "{failure:?}"
        );
    }

    #[tokio::test]
    async fn a_drawing_that_draws_itself_only_ends_the_child() {
        let page = "<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> /XObject << /X1 6 0 R >> >> >>";
        let form = stream(
            "/X1 Do",
            "/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /X1 6 0 R >> >>",
        );
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>".to_string(),
            page.to_string(),
            stream("/X1 Do", ""),
            FONT.to_string(),
        ];
        objects.push(form);
        let failure = run(test_command(DocumentKind::Pdf), &pdf(&objects))
            .await
            .expect_err("refused");
        assert!(
            matches!(failure, DocumentTextFailure::Exited(_)),
            "{failure:?}"
        );
    }

    #[tokio::test]
    async fn a_page_without_a_media_box_only_ends_the_child() {
        let file = one_page("<< /Type /Pages /Kids [3 0 R] /Count 1 >>", PAGE, &[]);
        let failure = run(test_command(DocumentKind::Pdf), &file)
            .await
            .expect_err("refused");
        assert!(
            matches!(failure, DocumentTextFailure::Exited(_)),
            "{failure:?}"
        );
    }

    #[tokio::test]
    async fn a_page_that_unpacks_to_gigabytes_only_ends_the_child() {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(b"BT /F1 12 Tf ").expect("compress");
        let shown = b"(aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa) Tj ".repeat(32 * 1024);
        for _ in 0..120 {
            encoder.write_all(&shown).expect("compress");
        }
        let packed = encoder.finish().expect("compress");
        let mut file = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        let head = format!(
            "<< /Filter /FlateDecode /Length {} >>\nstream\n",
            packed.len()
        );
        let objects: [&[u8]; 5] = [
            b"<< /Type /Catalog /Pages 2 0 R >>",
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>",
            PAGE.as_bytes(),
            &[head.as_bytes(), &packed, b"\nendstream"].concat(),
            FONT.as_bytes(),
        ];
        for (index, object) in objects.iter().enumerate() {
            offsets.push(file.len());
            file.extend(format!("{} 0 obj\n", index + 1).bytes());
            file.extend_from_slice(object);
            file.extend_from_slice(b"\nendobj\n");
        }
        finish_pdf(&mut file, &offsets);
        let failure = run(test_command(DocumentKind::Pdf), &file)
            .await
            .expect_err("refused");
        let DocumentTextFailure::Exited(status) = failure else {
            panic!("{failure:?}");
        };
        // A refused allocation aborts; without the cap the page is read to its end.
        assert_eq!(status.signal(), Some(libc::SIGABRT), "{status:?}");
    }

    #[tokio::test]
    async fn bytes_that_are_not_a_pdf_are_refused() {
        let failure = run(test_command(DocumentKind::Pdf), b"not a pdf")
            .await
            .expect_err("refused");
        assert!(
            matches!(failure, DocumentTextFailure::Exited(_)),
            "{failure:?}"
        );
    }

    #[test]
    fn only_the_framed_text_is_read() {
        let mut output = b"running 1 test\n".to_vec();
        output.extend_from_slice(BEGIN);
        output.extend_from_slice(b"page text");
        output.extend_from_slice(END);
        output.extend_from_slice(b"test result: ok\n");
        assert_eq!(framed_text(&output).as_deref(), Some("page text"));

        let mut empty = BEGIN.to_vec();
        empty.extend_from_slice(END);
        assert_eq!(framed_text(&empty).as_deref(), Some(""));

        assert_eq!(framed_text(BEGIN), None);
        assert_eq!(framed_text(b"page text"), None);
    }
}
