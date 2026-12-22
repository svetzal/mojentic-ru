# Example: File Tools

The file tools let a model work with files inside one directory, the sandbox. They are
reference implementations: use them directly, or adapt them.

Each tool takes a `FilesystemGateway`, which holds the sandbox and checks every path.

## Available Tools

| Type | Tool name | Purpose |
|------|-----------|---------|
| `ListFilesTool` | `list_files` | List one directory, with an optional extension filter |
| `ListAllFilesTool` | `list_all_files` | List a directory and its subdirectories |
| `ReadFileTool` | `read_file` | Read a file |
| `WriteFileTool` | `write_file` | Write a file and replace its content |
| `CreateDirectoryTool` | `create_directory` | Create a directory and its parents |
| `FindFilesByGlobTool` | `find_files_by_glob` | Find files and directories by path |
| `FindFilesContainingTool` | `find_files_containing` | Find files by content, with a regular expression |
| `FindLinesMatchingTool` | `find_lines_matching` | Find lines in a file, with a regular expression |

## Usage

```rust,no_run
use mojentic::llm::tools::file_manager::{FilesystemGateway, ReadFileTool, WriteFileTool};
use mojentic::llm::tools::LlmTool;
use mojentic::prelude::*;
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<()> {
    let broker = LlmBroker::new("qwen3:32b", Arc::new(OllamaGateway::new()), None);

    let files = FilesystemGateway::new("./workspace")?;
    let tools: Vec<Box<dyn LlmTool>> = vec![
        Box::new(ReadFileTool::new(files.clone())),
        Box::new(WriteFileTool::new(files)),
    ];

    let messages = vec![LlmMessage::user(
        "Create a file named 'hello.txt' with the content 'Hello, World!'",
    )];
    let response = broker.generate(&messages, Some(&tools), None, None).await?;
    println!("{response}");

    Ok(())
}
```

The directory must exist before you create the gateway.

## Security

### Paths

The gateway follows the symbolic links in a path, and refuses a path that leads outside the
sandbox. This includes paths of new files and folders. The tool then returns an error, and
the model can read it.

Symbolic links that stay inside the sandbox work. The recursive searches treat links in this
way:

- They skip a link that leads outside, leads nowhere or forms a cycle.
- They visit each directory once. Files in a linked directory have the path without the
  link, if the search finds that path too.

`list_files` shows the name of every entry, also of a link that leads outside. The target
stays closed.

The sandbox has these limits:

- The gateway checks a path and then uses it. Another process that can change the sandbox
  can put a link there between the two steps.
- A hard link to an outside file looks like any other file.

If untrusted processes can write to the directory, use the isolation of the operating system
too, such as a container.

### Patterns

In a glob, `*` stands for any text in one name, `?` for one character, `[ab]` for one of
these characters and `[!ab]` for any other character. `**` stands for any number of
directories. The glob must match the whole path below the directory of the search. A glob
that leads outside the sandbox gives no error. It finds nothing there.

A pattern cannot make a search run without end, so there is no time limit. A glob search
reads each directory at most once for each part of the glob. A regular expression takes time
in proportion to the length of the text, and one that is too large is an error.
