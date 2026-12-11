use crate::cmd;
use crate::cmd::{Failure, Handle};

#[derive(clap::Args, Debug)]
pub(crate) struct Repl {}

impl Repl {
  fn repl(&self) -> Result<(), Failure> {
    eprintln!("read eval loop!");
    Ok(())
  }
}

impl Handle for Repl {
  fn handle(&self) {
    cmd::finish(self.repl());
  }
}
