//! `karst` Tier-2 Plugin ABI v1 host (`WasmPlugin`), JSON marshaling, and SQL output validation.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use karst_catalog_gravitino::{parse_json, JsonValue};
use karst_core::{sha256_hex, ExecutionPlan, ExternalMacroEvaluator};
use karst_syntax::{parse_file, parse_query, Severity};

use crate::error::WasmError;
use crate::vm::{ExportKind, Val, WasmInstance, WasmModule};

pub const ABI_VERSION: i32 = 1;
pub const DEFAULT_FUEL: u64 = 10_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginManifest {
    pub abi_version: i32,
    pub sha256: String,
    pub hooks: Vec<String>,
    pub initial_memory_pages: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroRequest {
    pub macro_name: String,
    pub args: Vec<String>,
    pub env: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroResponse {
    pub sql_fragment: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerateRequest {
    pub project: String,
    pub env: String,
    pub config_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedModel {
    pub virtual_path: String,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerateResponse {
    pub models: Vec<GeneratedModel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintDiagnostic {
    pub severity: String,
    pub model: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintResponse {
    pub diagnostics: Vec<LintDiagnostic>,
}

#[derive(Debug, Clone)]
pub struct WasmPlugin {
    sha256: String,
    module: WasmModule,
}

impl WasmPlugin {
    pub fn from_file(path: &Path) -> Result<Self, WasmError> {
        let bytes = fs::read(path).map_err(|e| {
            WasmError::InvalidBinary(format!("failed to read `{}`: {e}", path.display()))
        })?;
        Self::from_bytes(bytes)
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, WasmError> {
        let sha256 = sha256_hex(&bytes);
        let module = WasmModule::decode(&bytes)?;

        if !matches!(module.exports.get("memory"), Some((ExportKind::Memory, _))) {
            return Err(WasmError::MissingExport("memory".to_string()));
        }
        if !matches!(
            module.exports.get("karst_alloc"),
            Some((ExportKind::Func, _))
        ) {
            return Err(WasmError::MissingExport("karst_alloc".to_string()));
        }

        let mut inst = WasmInstance::instantiate(module.clone(), DEFAULT_FUEL)?;
        let res = inst.call("karst_abi_version", &[])?;
        let ver = res.first().and_then(|v| v.as_i32()).ok_or_else(|| {
            WasmError::InvalidBinary("karst_abi_version did not return i32".into())
        })?;
        if ver != ABI_VERSION {
            return Err(WasmError::AbiMismatch {
                expected: ABI_VERSION,
                found: ver,
            });
        }

        Ok(Self { sha256, module })
    }

    #[must_use]
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    #[must_use]
    pub fn manifest(&self) -> PluginManifest {
        let hooks = ["eval_macro", "generate_models", "lint_plan"]
            .into_iter()
            .filter(|h| matches!(self.module.exports.get(*h), Some((ExportKind::Func, _))))
            .map(str::to_string)
            .collect();
        PluginManifest {
            abi_version: ABI_VERSION,
            sha256: self.sha256.clone(),
            hooks,
            initial_memory_pages: self.module.initial_memory_pages,
        }
    }

    pub fn eval_macro(&self, req: &MacroRequest, fuel: u64) -> Result<MacroResponse, WasmError> {
        let mut req_map = BTreeMap::new();
        req_map.insert(
            "macro_name".to_string(),
            JsonValue::String(req.macro_name.clone()),
        );
        req_map.insert(
            "args".to_string(),
            JsonValue::Array(req.args.iter().cloned().map(JsonValue::String).collect()),
        );
        req_map.insert("env".to_string(), JsonValue::String(req.env.clone()));
        let req_json = JsonValue::Object(req_map).to_json_string();

        let resp_str = self.call_json_hook("eval_macro", &req_json, fuel)?;
        let parsed = parse_json(&resp_str).map_err(WasmError::InvalidOutput)?;
        let sql_fragment = parsed
            .get("sql_fragment")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                WasmError::InvalidOutput("MacroResponse missing `sql_fragment`".to_string())
            })?
            .to_string();

        // Validate returned SQL fragment through karst-syntax before returning to host
        let check_expr = parse_query(&format!("SELECT {sql_fragment}"));
        let expr_ok = check_expr
            .diagnostics
            .iter()
            .all(|d| d.severity != Severity::Error);
        if !expr_ok {
            let check_q = parse_query(&sql_fragment);
            if check_q
                .diagnostics
                .iter()
                .any(|d| d.severity == Severity::Error)
            {
                return Err(WasmError::InvalidOutput(format!(
                    "eval_macro returned invalid SQL fragment `{sql_fragment}`"
                )));
            }
        }

        Ok(MacroResponse { sql_fragment })
    }

    pub fn generate_models(
        &self,
        req: &GenerateRequest,
        fuel: u64,
    ) -> Result<GenerateResponse, WasmError> {
        let mut req_map = BTreeMap::new();
        req_map.insert(
            "project".to_string(),
            JsonValue::String(req.project.clone()),
        );
        req_map.insert("env".to_string(), JsonValue::String(req.env.clone()));
        req_map.insert(
            "config_json".to_string(),
            JsonValue::String(req.config_json.clone()),
        );
        let req_json = JsonValue::Object(req_map).to_json_string();

        let resp_str = self.call_json_hook("generate_models", &req_json, fuel)?;
        let parsed = parse_json(&resp_str).map_err(WasmError::InvalidOutput)?;
        let arr = parsed
            .get("models")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                WasmError::InvalidOutput("GenerateResponse missing `models` array".to_string())
            })?;

        let mut models = Vec::with_capacity(arr.len());
        for item in arr {
            let virtual_path = item
                .get("virtual_path")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    WasmError::InvalidOutput("GeneratedModel missing `virtual_path`".to_string())
                })?
                .to_string();
            let sql = item
                .get("sql")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    WasmError::InvalidOutput("GeneratedModel missing `sql`".to_string())
                })?
                .to_string();

            let check = parse_file(&sql);
            if check
                .diagnostics
                .iter()
                .any(|d| d.severity == Severity::Error)
            {
                return Err(WasmError::InvalidOutput(format!(
                    "generated model `{virtual_path}` failed syntax check"
                )));
            }
            models.push(GeneratedModel { virtual_path, sql });
        }

        Ok(GenerateResponse { models })
    }

    pub fn lint_plan(&self, plan: &ExecutionPlan, fuel: u64) -> Result<LintResponse, WasmError> {
        let plan_json = plan.to_json();
        let resp_str = self.call_json_hook("lint_plan", &plan_json, fuel)?;
        let parsed = parse_json(&resp_str).map_err(WasmError::InvalidOutput)?;
        let arr = parsed
            .get("diagnostics")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                WasmError::InvalidOutput("LintResponse missing `diagnostics` array".to_string())
            })?;

        let mut diagnostics = Vec::with_capacity(arr.len());
        for d in arr {
            let severity = d
                .get("severity")
                .and_then(JsonValue::as_str)
                .unwrap_or("warning")
                .to_string();
            let model = d
                .get("model")
                .and_then(JsonValue::as_str)
                .map(str::to_string);
            let message = d
                .get("message")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string();
            diagnostics.push(LintDiagnostic {
                severity,
                model,
                message,
            });
        }
        Ok(LintResponse { diagnostics })
    }

    fn call_json_hook(
        &self,
        hook_name: &str,
        input_json: &str,
        fuel: u64,
    ) -> Result<String, WasmError> {
        let mut inst = WasmInstance::instantiate(self.module.clone(), fuel)?;
        let in_bytes = input_json.as_bytes();
        let in_len = u32::try_from(in_bytes.len())
            .map_err(|_| WasmError::Trap("input JSON exceeds 32-bit guest address space".into()))?;

        let alloc_res = inst.call("karst_alloc", &[Val::I32(in_len as i32)])?;
        let in_ptr = alloc_res
            .first()
            .and_then(|v| v.as_i32())
            .ok_or_else(|| WasmError::Trap("karst_alloc did not return i32".into()))?
            as u32;
        inst.write_bytes(in_ptr, in_bytes)?;

        let hook_res = inst.call(
            hook_name,
            &[Val::I32(in_ptr as i32), Val::I32(in_len as i32)],
        )?;
        let packed = hook_res.first().and_then(|v| v.as_i64()).ok_or_else(|| {
            WasmError::InvalidOutput(format!("hook `{hook_name}` did not return i64"))
        })? as u64;

        let out_ptr = (packed >> 32) as u32;
        let out_len = (packed & 0xffff_ffff) as u32;
        let out_bytes = inst.read_bytes(out_ptr, out_len)?;
        std::str::from_utf8(out_bytes)
            .map(str::to_string)
            .map_err(|_| WasmError::InvalidOutput("hook output is not valid UTF-8".into()))
    }
}

impl ExternalMacroEvaluator for WasmPlugin {
    fn eval_macro(
        &self,
        macro_name: &str,
        args: &[String],
        env: &str,
    ) -> Result<Option<(String, String)>, String> {
        if !matches!(
            self.module.exports.get("eval_macro"),
            Some((ExportKind::Func, _))
        ) {
            return Ok(None);
        }
        let resp = Self::eval_macro(
            self,
            &MacroRequest {
                macro_name: macro_name.to_string(),
                args: args.to_vec(),
                env: env.to_string(),
            },
            DEFAULT_FUEL,
        )
        .map_err(|e| e.to_string())?;
        Ok(Some((resp.sql_fragment, self.sha256.clone())))
    }
}

/// Collection of loaded Tier-2 WASM plugins acting as a single `ExternalMacroEvaluator` and plan linter.
#[derive(Debug, Clone)]
pub struct WasmPluginSet {
    pub plugins: Vec<WasmPlugin>,
    pub fuel: u64,
}

impl Default for WasmPluginSet {
    fn default() -> Self {
        Self {
            plugins: Vec::new(),
            fuel: DEFAULT_FUEL,
        }
    }
}

impl WasmPluginSet {
    #[must_use]
    pub fn new(plugins: Vec<WasmPlugin>) -> Self {
        Self {
            plugins,
            fuel: DEFAULT_FUEL,
        }
    }

    pub fn generate_all(
        &self,
        project: &str,
        env: &str,
        config_json: &str,
    ) -> Result<Vec<GeneratedModel>, WasmError> {
        let mut out = Vec::new();
        for p in &self.plugins {
            if matches!(
                p.module.exports.get("generate_models"),
                Some((ExportKind::Func, _))
            ) {
                let mut res = p.generate_models(
                    &GenerateRequest {
                        project: project.to_string(),
                        env: env.to_string(),
                        config_json: config_json.to_string(),
                    },
                    self.fuel,
                )?;
                out.append(&mut res.models);
            }
        }
        Ok(out)
    }

    pub fn lint_all(&self, plan: &ExecutionPlan) -> Result<Vec<LintDiagnostic>, WasmError> {
        let mut out = Vec::new();
        for p in &self.plugins {
            if matches!(
                p.module.exports.get("lint_plan"),
                Some((ExportKind::Func, _))
            ) {
                let mut res = p.lint_plan(plan, self.fuel)?;
                out.append(&mut res.diagnostics);
            }
        }
        Ok(out)
    }
}

impl ExternalMacroEvaluator for WasmPluginSet {
    fn eval_macro(
        &self,
        macro_name: &str,
        args: &[String],
        env: &str,
    ) -> Result<Option<(String, String)>, String> {
        for p in &self.plugins {
            if matches!(
                p.module.exports.get("eval_macro"),
                Some((ExportKind::Func, _))
            ) {
                let resp = p
                    .eval_macro(
                        &MacroRequest {
                            macro_name: macro_name.to_string(),
                            args: args.to_vec(),
                            env: env.to_string(),
                        },
                        self.fuel,
                    )
                    .map_err(|e| e.to_string())?;
                return Ok(Some((resp.sql_fragment, p.sha256().to_string())));
            }
        }
        Ok(None)
    }
}
