use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{MojenticError, Result};
use crate::llm::tools::sandbox::Sandbox;
use crate::llm::tools::sandbox_glob::find_by_glob;
use crate::llm::tools::{FunctionDescriptor, LlmTool, ToolDescriptor};

/// A gateway for interacting with the filesystem within a sandboxed base path.
///
/// A path that leads outside the base path is refused, also when it does so through
/// symbolic links. Links that stay inside work. This includes paths of new files. The
/// recursive methods skip links that lead outside, lead nowhere or form a cycle, and visit
/// each directory once.
///
/// # Limits
///
/// The check and the use of a path are separate steps. Another process that can change the
/// sandbox can put a link there between them. A hard link to an outside file looks like any
/// other file. Where untrusted processes share the directory, use the isolation of the
/// operating system too.
#[derive(Debug, Clone)]
pub struct FilesystemGateway {
    sandbox: Sandbox,
}

impl FilesystemGateway {
    /// Creates a new FilesystemGateway with the specified base path.
    pub fn new<P: AsRef<Path>>(base_path: P) -> Result<Self> {
        let base_path = base_path.as_ref();

        if !base_path.is_dir() {
            return Err(MojenticError::ToolError(format!(
                "Base path {:?} is not a directory",
                base_path
            )));
        }

        Ok(Self {
            sandbox: Sandbox::new(base_path)?,
        })
    }

    /// Resolves a path relative to the base path and ensures it stays within the sandbox.
    ///
    /// Follows every symbolic link in the path. The path does not have to exist. For a new
    /// file, or for a link whose target is missing, the result is the place that a write
    /// would create.
    ///
    /// # Errors
    ///
    /// Returns an error if the path leads outside the sandbox, or if its links form a cycle.
    pub fn resolve_path<P: AsRef<Path>>(&self, path: P) -> Result<PathBuf> {
        self.sandbox.resolve(path.as_ref())
    }

    /// Lists files in a directory (non-recursive).
    ///
    /// The result has the name of every entry, also of a link that leads outside.
    pub fn ls<P: AsRef<Path>>(&self, path: P) -> Result<Vec<String>> {
        let resolved_path = self.resolve_path(path)?;

        fs::read_dir(&resolved_path)?
            .map(|entry| self.sandbox.relative(&entry?.path()))
            .collect()
    }

    /// Lists all files recursively in a directory.
    pub fn list_all_files<P: AsRef<Path>>(&self, path: P) -> Result<Vec<String>> {
        let resolved_path = self.resolve_path(path)?;

        self.sandbox
            .files_below(resolved_path)?
            .iter()
            .map(|file| self.sandbox.relative(&file.path))
            .collect()
    }

    /// Finds files and directories matching a glob pattern, in alphabetical order.
    ///
    /// A part of the pattern that leads outside the sandbox matches nothing. This includes
    /// `..`, an absolute pattern and a symbolic link.
    ///
    /// # Errors
    ///
    /// Returns an error if the pattern is not a valid glob.
    pub fn find_files_by_glob<P: AsRef<Path>>(
        &self,
        path: P,
        pattern: &str,
    ) -> Result<Vec<String>> {
        let resolved_path = self.resolve_path(path)?;

        find_by_glob(&self.sandbox, resolved_path, pattern)
            .map_err(|e| MojenticError::ToolError(format!("Invalid glob pattern: {}", e)))?
            .iter()
            .map(|path| self.sandbox.relative(path))
            .collect()
    }

    /// Finds files containing text matching a regex pattern.
    pub fn find_files_containing<P: AsRef<Path>>(
        &self,
        path: P,
        pattern: &str,
    ) -> Result<Vec<String>> {
        let resolved_path = self.resolve_path(path)?;
        let regex = parse_regex(pattern)?;

        self.sandbox
            .files_below(resolved_path)?
            .iter()
            .filter(|file| file.is_regular_file)
            // Skip files that can't be read as text
            .filter(|file| {
                fs::read_to_string(&file.location).is_ok_and(|text| regex.is_match(&text))
            })
            .map(|file| self.sandbox.relative(&file.path))
            .collect()
    }

    /// Finds all lines in a file matching a regex pattern.
    pub fn find_lines_matching<P: AsRef<Path>>(
        &self,
        path: P,
        file_name: &str,
        pattern: &str,
    ) -> Result<Vec<Value>> {
        let file_path = self.sandbox.resolve_file(path.as_ref(), file_name)?;
        let regex = parse_regex(pattern)?;

        let content = fs::read_to_string(&file_path)?;
        let mut matching_lines = Vec::new();

        for (i, line) in content.lines().enumerate() {
            if regex.is_match(line) {
                matching_lines.push(json!({
                    "line_number": i + 1,
                    "content": line
                }));
            }
        }

        Ok(matching_lines)
    }

    /// Reads the content of a file.
    pub fn read<P: AsRef<Path>>(&self, path: P, file_name: &str) -> Result<String> {
        let file_path = self.sandbox.resolve_file(path.as_ref(), file_name)?;
        Ok(fs::read_to_string(file_path)?)
    }

    /// Writes content to a file.
    pub fn write<P: AsRef<Path>>(&self, path: P, file_name: &str, content: &str) -> Result<()> {
        let file_path = self.sandbox.resolve_file(path.as_ref(), file_name)?;
        fs::write(file_path, content)?;
        Ok(())
    }
}

// The `regex` crate matches in linear time and limits the size of a compiled pattern.
fn parse_regex(pattern: &str) -> Result<Regex> {
    Regex::new(pattern)
        .map_err(|e| MojenticError::ToolError(format!("Invalid regex pattern: {}", e)))
}

/// Tool for listing files in a directory (non-recursive).
#[derive(Clone)]
pub struct ListFilesTool {
    fs: FilesystemGateway,
}

impl ListFilesTool {
    pub fn new(fs: FilesystemGateway) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl LlmTool for ListFilesTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "list_files".to_string(),
                description: "List files in the specified directory (non-recursive), optionally filtered by extension. Use this when you need to see what files are available in a specific directory without including subdirectories.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "The path relative to the sandbox root to list files from. For example, '.' for the root directory, 'src' for the src directory, or 'docs/images' for a nested directory."
                        },
                        "extension": {
                            "type": "string",
                            "description": "The file extension to filter by (e.g., '.py', '.txt', '.md'). If not provided, all files will be listed. For example, using '.py' will only list Python files in the directory."
                        }
                    },
                    "additionalProperties": false,
                    "required": ["path"]
                }),
            },
        }
    }

    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &crate::llm::tools::ToolRunCtx,
    ) -> Result<Value> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'path' parameter".to_string()))?;

        let extension = args.get("extension").and_then(|v| v.as_str());

        let files = self.fs.ls(path)?;

        let filtered: Vec<String> = if let Some(ext) = extension {
            files.into_iter().filter(|f| f.ends_with(ext)).collect()
        } else {
            files
        };

        Ok(json!(filtered))
    }
    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

/// Tool for reading the entire content of a file.
#[derive(Clone)]
pub struct ReadFileTool {
    fs: FilesystemGateway,
}

impl ReadFileTool {
    pub fn new(fs: FilesystemGateway) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl LlmTool for ReadFileTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "read_file".to_string(),
                description: "Read the entire content of a file as a string. Use this when you need to access or analyze the complete contents of a file.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "The full relative path including the filename of the file to read. For example, 'README.md' for a file in the root directory, 'src/main.py' for a file in the src directory, or 'docs/images/diagram.png' for a file in a nested directory."
                        }
                    },
                    "additionalProperties": false,
                    "required": ["path"]
                }),
            },
        }
    }

    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &crate::llm::tools::ToolRunCtx,
    ) -> Result<Value> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'path' parameter".to_string()))?;

        let (directory, file_name) = split_path(path);
        let content = self.fs.read(directory, file_name)?;
        Ok(json!(content))
    }
    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

/// Tool for writing content to a file, completely overwriting any existing content.
#[derive(Clone)]
pub struct WriteFileTool {
    fs: FilesystemGateway,
}

impl WriteFileTool {
    pub fn new(fs: FilesystemGateway) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl LlmTool for WriteFileTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "write_file".to_string(),
                description: "Write content to a file, completely overwriting any existing content. Use this when you want to replace the entire contents of a file with new content.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "The full relative path including the filename where the file should be written. For example, 'output.txt' for a file in the root directory, 'src/main.py' for a file in the src directory, or 'docs/images/diagram.png' for a file in a nested directory."
                        },
                        "content": {
                            "type": "string",
                            "description": "The content to write to the file. This will completely replace any existing content in the file. For example, 'Hello, world!' for a simple text file, or a JSON string for a configuration file."
                        }
                    },
                    "additionalProperties": false,
                    "required": ["path", "content"]
                }),
            },
        }
    }

    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &crate::llm::tools::ToolRunCtx,
    ) -> Result<Value> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'path' parameter".to_string()))?;

        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'content' parameter".to_string()))?;

        let (directory, file_name) = split_path(path);
        self.fs.write(directory, file_name, content)?;
        Ok(json!(format!("Successfully wrote to {}", path)))
    }
    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

/// Tool for listing all files recursively in a directory.
#[derive(Clone)]
pub struct ListAllFilesTool {
    fs: FilesystemGateway,
}

impl ListAllFilesTool {
    pub fn new(fs: FilesystemGateway) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl LlmTool for ListAllFilesTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "list_all_files".to_string(),
                description: "List all files recursively in the specified directory, including files in subdirectories. Use this when you need a complete inventory of all files in a directory and its subdirectories.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "The path relative to the sandbox root to list files from recursively. For example, '.' for the root directory and all subdirectories, 'src' for the src directory and all its subdirectories, or 'docs/images' for a nested directory and its subdirectories."
                        }
                    },
                    "additionalProperties": false,
                    "required": ["path"]
                }),
            },
        }
    }

    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &crate::llm::tools::ToolRunCtx,
    ) -> Result<Value> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'path' parameter".to_string()))?;

        let files = self.fs.list_all_files(path)?;
        Ok(json!(files))
    }
    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

/// Tool for finding files matching a glob pattern.
#[derive(Clone)]
pub struct FindFilesByGlobTool {
    fs: FilesystemGateway,
}

impl FindFilesByGlobTool {
    pub fn new(fs: FilesystemGateway) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl LlmTool for FindFilesByGlobTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "find_files_by_glob".to_string(),
                description: "Find files matching a glob pattern in the specified directory. Use this when you need to locate files with specific patterns in their names or paths (e.g., all Python files with '*.py' or all text files in any subdirectory with '**/*.txt').".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "The path relative to the sandbox root to search in. For example, '.' for the root directory, 'src' for the src directory, or 'docs/images' for a nested directory."
                        },
                        "pattern": {
                            "type": "string",
                            "description": "The glob pattern to match files against. Examples: '*.py' for all Python files in the specified directory, '**/*.txt' for all text files in the specified directory and any subdirectory, or '**/*test*.py' for all Python files with 'test' in their name in the specified directory and any subdirectory."
                        }
                    },
                    "additionalProperties": false,
                    "required": ["path", "pattern"]
                }),
            },
        }
    }

    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &crate::llm::tools::ToolRunCtx,
    ) -> Result<Value> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'path' parameter".to_string()))?;

        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'pattern' parameter".to_string()))?;

        let files = self.fs.find_files_by_glob(path, pattern)?;
        Ok(json!(files))
    }
    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

/// Tool for finding files containing text matching a regex pattern.
#[derive(Clone)]
pub struct FindFilesContainingTool {
    fs: FilesystemGateway,
}

impl FindFilesContainingTool {
    pub fn new(fs: FilesystemGateway) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl LlmTool for FindFilesContainingTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "find_files_containing".to_string(),
                description: "Find files containing text matching a regex pattern in the specified directory. Use this when you need to search for specific content across multiple files, such as finding all files that contain a particular function name or text string.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "The path relative to the sandbox root to search in. For example, '.' for the root directory, 'src' for the src directory, or 'docs/images' for a nested directory."
                        },
                        "pattern": {
                            "type": "string",
                            "description": "The regex pattern to search for in files. Examples: 'function\\s+main' to find files containing a main function, 'import\\s+os' to find files importing the os module, or 'TODO|FIXME' to find files containing TODO or FIXME comments. The pattern uses Rust's regex crate syntax."
                        }
                    },
                    "additionalProperties": false,
                    "required": ["path", "pattern"]
                }),
            },
        }
    }

    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &crate::llm::tools::ToolRunCtx,
    ) -> Result<Value> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'path' parameter".to_string()))?;

        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'pattern' parameter".to_string()))?;

        let files = self.fs.find_files_containing(path, pattern)?;
        Ok(json!(files))
    }
    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

/// Tool for finding all lines in a file matching a regex pattern.
#[derive(Clone)]
pub struct FindLinesMatchingTool {
    fs: FilesystemGateway,
}

impl FindLinesMatchingTool {
    pub fn new(fs: FilesystemGateway) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl LlmTool for FindLinesMatchingTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "find_lines_matching".to_string(),
                description: "Find all lines in a file matching a regex pattern, returning both line numbers and content. Use this when you need to locate specific patterns within a single file and need to know exactly where they appear.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "The full relative path including the filename of the file to search in. For example, 'README.md' for a file in the root directory, 'src/main.py' for a file in the src directory, or 'docs/images/diagram.png' for a file in a nested directory."
                        },
                        "pattern": {
                            "type": "string",
                            "description": "The regex pattern to match lines against. Examples: 'def\\s+\\w+' to find all function definitions, 'class\\s+\\w+' to find all class definitions, or 'TODO|FIXME' to find all TODO or FIXME comments. The pattern uses Rust's regex crate syntax."
                        }
                    },
                    "additionalProperties": false,
                    "required": ["path", "pattern"]
                }),
            },
        }
    }

    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &crate::llm::tools::ToolRunCtx,
    ) -> Result<Value> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'path' parameter".to_string()))?;

        let pattern = args
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'pattern' parameter".to_string()))?;

        let (directory, file_name) = split_path(path);
        let lines = self.fs.find_lines_matching(directory, file_name, pattern)?;
        Ok(json!(lines))
    }
    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

/// Tool for creating a new directory.
#[derive(Clone)]
pub struct CreateDirectoryTool {
    fs: FilesystemGateway,
}

impl CreateDirectoryTool {
    pub fn new(fs: FilesystemGateway) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl LlmTool for CreateDirectoryTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "create_directory".to_string(),
                description: "Create a new directory at the specified path. If the directory already exists, this operation will succeed without error. Use this when you need to create a directory structure before writing files to it.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "The relative path where the directory should be created. For example, 'new_folder' for a directory in the root, 'src/new_folder' for a directory in the src directory, or 'docs/images/new_folder' for a nested directory. Parent directories will be created automatically if they don't exist."
                        }
                    },
                    "additionalProperties": false,
                    "required": ["path"]
                }),
            },
        }
    }

    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &crate::llm::tools::ToolRunCtx,
    ) -> Result<Value> {
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MojenticError::ToolError("Missing 'path' parameter".to_string()))?;

        let resolved_path = self.fs.resolve_path(path)?;
        fs::create_dir_all(&resolved_path)?;
        Ok(json!(format!("Successfully created directory '{}'", path)))
    }
    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

fn split_path(path: &str) -> (&str, &str) {
    let path_obj = Path::new(path);
    let directory = path_obj.parent().and_then(|p| p.to_str()).unwrap_or(".");
    let file_name = path_obj.file_name().and_then(|f| f.to_str()).unwrap_or("");
    (directory, file_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_filesystem_gateway_new() {
        let temp_dir = TempDir::new().unwrap();
        let gateway = FilesystemGateway::new(temp_dir.path());
        assert!(gateway.is_ok());
    }

    #[test]
    fn test_resolve_path_security() {
        let temp_dir = TempDir::new().unwrap();
        let gateway = FilesystemGateway::new(temp_dir.path()).unwrap();

        // Should fail - trying to escape sandbox
        let result = gateway.resolve_path("../../../etc/passwd");
        assert!(result.is_err());
    }

    #[test]
    fn test_ls() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(temp_dir.path().join("test.txt"), "content").unwrap();

        let gateway = FilesystemGateway::new(temp_dir.path()).unwrap();
        let files = gateway.ls(".").unwrap();

        assert_eq!(files.len(), 1);
        assert!(files[0].contains("test.txt"));
    }

    #[test]
    fn test_read_write() {
        let temp_dir = TempDir::new().unwrap();
        let gateway = FilesystemGateway::new(temp_dir.path()).unwrap();

        gateway.write(".", "test.txt", "Hello, world!").unwrap();
        let content = gateway.read(".", "test.txt").unwrap();

        assert_eq!(content, "Hello, world!");
    }

    /// A sandbox below a temporary directory that also holds `outside/secret.txt`.
    struct Fixture {
        temp_dir: TempDir,
        gateway: FilesystemGateway,
    }

    impl Fixture {
        fn new() -> Self {
            let temp_dir = TempDir::new().unwrap();
            fs::create_dir(temp_dir.path().join("outside")).unwrap();
            fs::write(temp_dir.path().join("outside/secret.txt"), "secret").unwrap();
            fs::create_dir(temp_dir.path().join("sandbox")).unwrap();
            let gateway = FilesystemGateway::new(temp_dir.path().join("sandbox")).unwrap();
            Self { temp_dir, gateway }
        }

        /// A sandbox with these files, each with the text "secret".
        fn with_files(files: &[&str]) -> Self {
            let fixture = Self::new();
            for file in files {
                let path = fixture.inside(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, "secret").unwrap();
            }
            fixture
        }

        fn inside(&self, path: &str) -> PathBuf {
            self.temp_dir.path().join("sandbox").join(path)
        }

        fn outside(&self, path: &str) -> PathBuf {
            self.temp_dir.path().join("outside").join(path)
        }

        #[cfg(unix)]
        fn link(&self, link: &str, target: impl AsRef<Path>) {
            std::os::unix::fs::symlink(target, self.inside(link)).unwrap();
        }

        fn glob(&self, pattern: &str) -> Vec<String> {
            self.gateway.find_files_by_glob(".", pattern).unwrap()
        }

        fn all_files(&self) -> Vec<String> {
            sorted(self.gateway.list_all_files(".").unwrap())
        }

        /// Asserts that reading, searching and writing this file are all refused.
        fn assert_refused(&self, path: &str, file_name: &str) {
            assert_escape(self.gateway.read(path, file_name));
            assert_escape(self.gateway.find_lines_matching(path, file_name, "."));
            assert_escape(self.gateway.write(path, file_name, "changed"));
            assert_eq!(fs::read_to_string(self.outside("secret.txt")).unwrap(), "secret");
            assert_eq!(fs::read_dir(self.outside("")).unwrap().count(), 1);
        }
    }

    fn sorted(mut paths: Vec<String>) -> Vec<String> {
        paths.sort();
        paths
    }

    fn assert_escape<T: std::fmt::Debug>(result: Result<T>) {
        let message = result.unwrap_err().to_string();
        assert!(message.contains("attempts to escape the sandbox"), "{message}");
    }

    async fn run_tool(tool: impl LlmTool, args: &[(&str, &str)]) -> Result<Value> {
        let args = args.iter().map(|(name, value)| (name.to_string(), json!(value))).collect();
        tool.run(&args, &crate::llm::tools::ToolRunCtx::default()).await
    }

    #[test]
    fn refuses_a_file_name_that_climbs_out() {
        let fixture = Fixture::with_files(&["sub/a.txt"]);

        fixture.assert_refused(".", "../outside/secret.txt");
        fixture.assert_refused("sub", "../../outside/secret.txt");
        fixture.assert_refused(".", "../outside/new.txt");
        fixture.assert_refused("..", "outside/secret.txt");
    }

    #[test]
    fn refuses_an_absolute_file_name_outside() {
        let fixture = Fixture::new();

        fixture.assert_refused(".", fixture.outside("secret.txt").to_str().unwrap());
        fixture.assert_refused(".", fixture.outside("new.txt").to_str().unwrap());
    }

    #[test]
    fn uses_a_file_name_that_stays_inside() {
        let fixture = Fixture::with_files(&["sub/a.txt", "b.txt"]);

        fixture.gateway.write(".", "sub/new.txt", "text").unwrap();

        assert_eq!(fixture.gateway.read(".", "sub/new.txt").unwrap(), "text");
        assert_eq!(fixture.gateway.read("sub", "../b.txt").unwrap(), "secret");
        let lines = fixture.gateway.find_lines_matching(".", "sub/a.txt", "secret").unwrap();
        assert_eq!(lines, vec![json!({"line_number": 1, "content": "secret"})]);
    }

    #[test]
    fn resolves_a_missing_folder_followed_by_its_parent() {
        let fixture = Fixture::new();

        fixture.gateway.write(".", "missing/../new.txt", "text").unwrap();

        assert_eq!(fs::read_to_string(fixture.inside("new.txt")).unwrap(), "text");
        assert_escape(fixture.gateway.resolve_path("missing/../../outside/new.txt"));
    }

    #[test]
    fn reports_a_missing_file_as_missing() {
        let error = Fixture::new().gateway.read(".", "missing.txt").unwrap_err();

        assert!(!error.to_string().contains("escape"), "{error}");
    }

    #[tokio::test]
    async fn tools_refuse_a_path_outside() {
        let fixture = Fixture::new();
        let gateway = || fixture.gateway.clone();
        let file = ("path", "../outside/secret.txt");
        let folder = ("path", "../outside");
        let pattern = ("pattern", "s");

        assert_escape(run_tool(ReadFileTool::new(gateway()), &[file]).await);
        assert_escape(run_tool(WriteFileTool::new(gateway()), &[file, ("content", "x")]).await);
        assert_escape(run_tool(FindLinesMatchingTool::new(gateway()), &[file, pattern]).await);
        assert_escape(run_tool(ListFilesTool::new(gateway()), &[folder]).await);
        assert_escape(run_tool(ListAllFilesTool::new(gateway()), &[folder]).await);
        assert_escape(run_tool(FindFilesByGlobTool::new(gateway()), &[folder, pattern]).await);
        assert_escape(run_tool(FindFilesContainingTool::new(gateway()), &[folder, pattern]).await);
        assert_escape(
            run_tool(CreateDirectoryTool::new(gateway()), &[("path", "../outside/new")]).await,
        );
        assert!(!fixture.outside("new").exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_links_that_lead_outside() {
        let fixture = Fixture::new();
        fixture.link("file", fixture.outside("secret.txt"));
        fixture.link("folder", fixture.outside(""));
        fixture.link("relative", "../outside");
        fixture.link("chain", "relative");

        fixture.assert_refused(".", "file");
        for folder in ["folder", "relative", "chain"] {
            fixture.assert_refused(folder, "secret.txt");
            fixture.assert_refused(folder, "new.txt");
            fixture.assert_refused(".", &format!("{folder}/new/deep.txt"));
            // The parent of the link's target, not the folder that holds the link.
            fixture.assert_refused(".", &format!("{folder}/../new.txt"));
            assert_escape(fixture.gateway.ls(folder));
            assert_escape(fixture.gateway.list_all_files(folder));
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_dangling_link_that_leads_outside() {
        let fixture = Fixture::new();
        fixture.link("absolute", fixture.outside("new.txt"));
        fixture.link("relative", "../outside/new.txt");
        fixture.link("chain", "relative");
        fixture.link("through_missing", "missing/../../outside/new.txt");

        for link in ["absolute", "relative", "chain", "through_missing"] {
            fixture.assert_refused(".", link);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_directory_refuses_links_that_lead_outside() {
        let fixture = Fixture::new();
        fixture.link("folder", fixture.outside(""));
        fixture.link("dangling", fixture.outside("new"));

        for path in ["folder/new", "folder/new/deep", "dangling", "dangling/deep"] {
            let tool = CreateDirectoryTool::new(fixture.gateway.clone());
            assert_escape(run_tool(tool, &[("path", path)]).await);
        }
        assert!(!fixture.outside("new").exists());
    }

    #[cfg(unix)]
    #[test]
    fn follows_links_that_stay_inside() {
        let fixture = Fixture::with_files(&["real/a.txt"]);
        fixture.link("folder", "real");
        fixture.link("file", fixture.inside("real/a.txt"));
        fixture.link("dangling", "real/new.txt");

        fixture.gateway.write(".", "dangling", "one").unwrap();
        fixture.gateway.write("folder", "other.txt", "two").unwrap();

        assert_eq!(fixture.gateway.read(".", "file").unwrap(), "secret");
        assert_eq!(fixture.gateway.read("folder", "a.txt").unwrap(), "secret");
        assert_eq!(fs::read_to_string(fixture.inside("real/new.txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(fixture.inside("real/other.txt")).unwrap(), "two");
    }

    #[cfg(unix)]
    #[test]
    fn works_in_a_base_path_that_is_a_link() {
        let fixture = Fixture::with_files(&["sub/a.txt"]);
        let base = fixture.temp_dir.path().join("base");
        std::os::unix::fs::symlink(fixture.inside(""), &base).unwrap();
        let gateway = FilesystemGateway::new(&base).unwrap();

        gateway.write("sub", "new.txt", "text").unwrap();

        assert_eq!(gateway.read(".", "sub/new.txt").unwrap(), "text");
        assert_eq!(gateway.read(".", base.join("sub/a.txt").to_str().unwrap()).unwrap(), "secret");
        assert_eq!(sorted(gateway.list_all_files(".").unwrap()), ["sub/a.txt", "sub/new.txt"]);
        assert_eq!(gateway.find_files_by_glob(".", "*/a.*").unwrap(), ["sub/a.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_links_that_form_a_cycle() {
        let fixture = Fixture::new();
        fixture.link("self", "self");
        fixture.link("through_missing", "missing/../through_missing");

        for link in ["self", "through_missing"] {
            assert!(fixture.gateway.read(".", link).is_err());
            assert!(fixture.gateway.write(".", link, "text").is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn recursive_searches_skip_links_that_lead_outside_or_nowhere() {
        let fixture = Fixture::with_files(&["a.txt"]);
        fixture.link("file.txt", fixture.outside("secret.txt"));
        fixture.link("folder", fixture.outside(""));
        fixture.link("dangling.txt", "missing.txt");
        fixture.link("self.txt", "self.txt");

        assert_eq!(fixture.all_files(), ["a.txt"]);
        assert_eq!(fixture.gateway.find_files_containing(".", "secret").unwrap(), ["a.txt"]);
        assert_eq!(fixture.glob("**/*.txt"), ["a.txt"]);
        assert_eq!(fixture.glob("*"), ["a.txt"]);
        assert_eq!(fixture.glob("folder/*"), Vec::<String>::new());
        assert_eq!(fixture.glob("folder/secret.txt"), Vec::<String>::new());
        assert_eq!(fixture.glob("folder/../outside/*"), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn a_plain_listing_shows_the_name_of_an_outside_link() {
        let fixture = Fixture::new();
        fixture.link("folder", fixture.outside(""));

        assert_eq!(fixture.gateway.ls(".").unwrap(), ["folder"]);
    }

    #[cfg(unix)]
    #[test]
    fn recursive_searches_visit_each_directory_once() {
        let fixture = Fixture::with_files(&["real/deep/a.txt"]);
        // "alias" sorts before "real", which must still give the path of the files.
        fixture.link("alias", "real");
        fixture.link("real/up", "..");

        let found = fixture.gateway.find_files_containing(".", "secret").unwrap();

        assert_eq!(fixture.all_files(), ["real/deep/a.txt"]);
        assert_eq!(found, ["real/deep/a.txt"]);
        assert_eq!(fixture.glob("**/*.txt"), ["real/deep/a.txt"]);
        assert_eq!(fixture.glob("alias/deep/*.txt"), ["alias/deep/a.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn recursive_searches_find_linked_files_inside() {
        let fixture = Fixture::with_files(&["a.txt"]);
        fixture.link("b.txt", "a.txt");

        assert_eq!(fixture.all_files(), ["a.txt", "b.txt"]);
        assert_eq!(fixture.glob("*.txt"), ["a.txt", "b.txt"]);
    }

    #[test]
    fn a_glob_finds_nothing_outside() {
        let fixture = Fixture::with_files(&["sub/a.txt"]);
        let outside = fixture.outside("*").to_str().unwrap().to_string();

        for pattern in [
            "../*",
            "../outside/*",
            "sub/../../outside/*",
            "*/../../outside/*",
            ".*/*",
            &outside,
        ] {
            assert_eq!(fixture.glob(pattern), Vec::<String>::new(), "{pattern}");
        }
    }

    #[test]
    fn a_glob_keeps_its_meaning_inside() {
        let fixture =
            Fixture::with_files(&["a.txt", "b.rs", ".hidden", "sub/c.txt", "sub/x/d.txt"]);

        for (pattern, expected) in [
            ("*", vec![".hidden", "a.txt", "b.rs", "sub"]),
            ("*.txt", vec!["a.txt"]),
            ("a.txt", vec!["a.txt"]),
            ("./a.txt", vec!["a.txt"]),
            ("?.rs", vec!["b.rs"]),
            ("[!b]*.txt", vec!["a.txt"]),
            ("[ab].*", vec!["a.txt", "b.rs"]),
            (".h*", vec![".hidden"]),
            ("*/", vec!["sub"]),
            ("**", vec!["sub", "sub/x"]),
            ("**/*.txt", vec!["a.txt", "sub/c.txt", "sub/x/d.txt"]),
            ("**/**/*.txt", vec!["a.txt", "sub/c.txt", "sub/x/d.txt"]),
            ("**/x/*", vec!["sub/x/d.txt"]),
            ("sub/**/d.txt", vec!["sub/x/d.txt"]),
            ("sub/../a.txt", vec!["sub/../a.txt"]),
            ("missing/*", vec![]),
            ("a.txt/*", vec![]),
        ] {
            assert_eq!(fixture.glob(pattern), expected, "{pattern}");
        }
        assert_eq!(fixture.gateway.find_files_by_glob("sub", "*.txt").unwrap(), ["sub/c.txt"]);
        assert!(fixture.gateway.find_files_by_glob(".", "a**").is_err());
        assert!(fixture.gateway.find_files_by_glob(".", "[a").is_err());

        let absolute = fixture.gateway.resolve_path(".").unwrap().join("sub/*.txt");
        assert_eq!(fixture.glob(absolute.to_str().unwrap()), ["sub/c.txt"]);
    }

    #[test]
    fn a_glob_with_many_wildcards_gives_each_path_once() {
        let fixture = Fixture::with_files(&["a/a/a/a/b.txt"]);

        assert_eq!(fixture.glob("**/a/**/a/**/b.txt"), ["a/a/a/a/b.txt"]);
        assert_eq!(fixture.glob("**/*/**/*/**/b.txt"), ["a/a/a/a/b.txt"]);
    }

    /// A walk that follows each way to reach a directory would not finish these searches.
    #[test]
    fn a_glob_reads_a_directory_once_for_each_part_of_the_pattern() {
        let deep = "a/".repeat(60);
        let fixture = Fixture::with_files(&[&format!("{deep}b.txt")]);
        for folder in 0..20 {
            fs::create_dir(fixture.inside(&format!("folder{folder}"))).unwrap();
        }

        assert_eq!(fixture.glob(&format!("{}b.txt", "**/a/".repeat(30))), [format!("{deep}b.txt")]);
        assert_eq!(fixture.glob(&format!("{}missing", "*/../".repeat(30))), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn many_links_to_a_parent_do_not_multiply_the_search() {
        let fixture = Fixture::with_files(&["a.txt"]);
        for link in 0..10 {
            fixture.link(&format!("link{link}"), ".");
        }

        assert_eq!(fixture.all_files(), ["a.txt"]);
        assert_eq!(fixture.glob("**/*.txt"), ["a.txt"]);
        assert_eq!(fixture.gateway.find_files_containing(".", "secret").unwrap(), ["a.txt"]);
    }
}
