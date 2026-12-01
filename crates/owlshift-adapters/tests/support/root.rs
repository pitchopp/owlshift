//! A child as the adapters' tests drive it: a [`Root`] that, unlike the
//! runner's, reaps the child when it waits for it. These tests run no
//! process tree, so no stop can reach a group id the reap freed; that a
//! driver never reaps its root is the runner's to hold (OWL-685).

use std::io;
use std::process::Child;

use owlshift_adapters::harness::{Root, Streams};

pub struct Reaped<'a>(pub &'a mut Child);

impl Root for Reaped<'_> {
    fn streams(&mut self) -> io::Result<Streams> {
        let not_piped = || io::Error::other("the test child needs piped standard streams");
        Ok(Streams {
            stdin: self.0.stdin.take().ok_or_else(not_piped)?,
            stdout: self.0.stdout.take().ok_or_else(not_piped)?,
            stderr: self.0.stderr.take().ok_or_else(not_piped)?,
        })
    }

    fn has_exited(&mut self) -> io::Result<bool> {
        Ok(self.0.try_wait()?.is_some())
    }

    fn exit_code(&mut self) -> io::Result<Option<i32>> {
        Ok(self.0.wait()?.code())
    }
}
