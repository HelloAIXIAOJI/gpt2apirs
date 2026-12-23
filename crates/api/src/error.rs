//! 错误  HTTP 响应。
//!
//!
//! # 按路径选格式
//!
//! 三种格式按路径分派：`/v1/messages` → Anthropic；其余 `/v1*` → OpenAI；
//! 管理面 → `{"detail": ...}`。客户端只认自己那一种，混用会导致二次解析失败。
//!
//! axum 的 `IntoResponse` 拿不到请求路径，因此用 [`ErrorFormat`] 在**构造时**显式指定。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use gpt2apirs_core::error::{anthropic_error_payload, openai_error_payload};
use gpt2apirs_core::AppError;

/// 错误响应的格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorFormat {
    /// OpenAI 兼容格式（`/v1/*`）。
    OpenAi,
    /// Anthropic 兼容格式（`/v1/messages`）。
    Anthropic,
    /// 管理面：`{"detail": ...}`。
    Admin,
}

/// 带格式信息的 API 错误。
#[derive(Debug)]
pub struct ApiError {
    /// 底层错误。
    pub error: AppError,
    /// 要求的输出格式。
    pub format: ErrorFormat,
}

impl ApiError {
    /// 以 OpenAI 格式包装。
    pub fn openai(error: impl Into<AppError>) -> Self {
        Self {
            error: error.into(),
            format: ErrorFormat::OpenAi,
        }
    }

    /// 以 Anthropic 格式包装。
    pub fn anthropic(error: impl Into<AppError>) -> Self {
        Self {
            error: error.into(),
            format: ErrorFormat::Anthropic,
        }
    }

    /// 以管理面格式包装。
    pub fn admin(error: impl Into<AppError>) -> Self {
        Self {
            error: error.into(),
            format: ErrorFormat::Admin,
        }
    }

    /// 按格式渲染响应体。
    pub fn payload(&self) -> serde_json::Value {
        match self.format {
            ErrorFormat::OpenAi => openai_error_payload(&self.error),
            ErrorFormat::Anthropic => anthropic_error_payload(&self.error),
            ErrorFormat::Admin => {
                let mut detail = serde_json::Map::new();
                detail.insert(
                    "message".to_string(),
                    serde_json::Value::String(self.error.message()),
                );
                detail.insert(
                    "code".to_string(),
                    serde_json::Value::String(self.error.error_code()),
                );
                detail.insert(
                    "type".to_string(),
                    serde_json::Value::String(self.error.error_type().to_string()),
                );
                // 参数错误要带上是哪个参数，否则调用方只能从 message 里抠字符串
                if let Some(param) = self.error.param() {
                    detail.insert(
                        "param".to_string(),
                        serde_json::Value::String(param.to_string()),
                    );
                }
                serde_json::json!({ "detail": serde_json::Value::Object(detail) })
            }
        }
    }
}

impl From<AppError> for ApiError {
    fn from(error: AppError) -> Self {
        Self::openai(error)
    }
}

/// 挂在响应上的错误码与原因，供调用日志中间件写进日志详情。
#[derive(Debug, Clone)]
pub struct ErrorCodeTag {
    /// 对外错误码（例如 `upstream_network_error`）。
    pub code: String,
    /// 失败原因原文（后台详情页看，不对外暴露）。
    pub message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.error.status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let payload = self.payload();

        // 内部错误记 error 级日志（对外只说 "internal error"）
        if status.is_server_error() {
            tracing::error!(
                error = %self.error.message(),
                code = %self.error.error_code(),
                "request failed with server error"
            );
        }

        let code = self.error.error_code().to_string();
        let mut response = (status, Json(payload)).into_response();
        // 上游限流同样要告诉客户端等多久 —— 以前只有我们自己产生的
        // `RateLimited` 才带头，上游 429 一路裸奔，客户端只能瞎重试。
        let retry_after = match &self.error {
            AppError::RateLimited { retry_after, .. } => *retry_after,
            AppError::Upstream { retry_after, .. } => *retry_after,
            _ => None,
        };
        if let Some(secs) = retry_after {
            if let Ok(value) = axum::http::HeaderValue::from_str(&secs.to_string()) {
                response
                    .headers_mut()
                    .insert(axum::http::header::RETRY_AFTER, value);
            }
        }
        // 中间件据此把错误码与原因写进调用日志详情
        let message = self.error.message().to_string();
        response.extensions_mut().insert(ErrorCodeTag { code, message });
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_payload_shape() {
        let err = ApiError::openai(AppError::Unauthorized {
            message: "bad key".to_string(),
        });
        let body = err.payload();
        assert_eq!(body["error"]["message"], "bad key");
        assert_eq!(body["error"]["type"], "authentication_error");
        assert_eq!(body["error"]["code"], "invalid_api_key");
    }

    /// 上游限流必须带 `Retry-After`：客户端才知道等多久。
    ///
    /// 以前只有我们自己产生的 `AppError::RateLimited` 才发这个头，
    /// 上游 429 一路裸奔 —— 而这条链路恰恰是限流最常发生的地方。
    #[tokio::test]
    async fn upstream_rate_limit_carries_retry_after() {
        let err = ApiError::openai(AppError::Upstream {
            message: "请等待约 3 分钟后再试".to_string(),
            code: "rate_limited".to_string(),
            retryable: true,
            status: 429,
            retry_after: Some(180),
        });
        let response = err.into_response();
        assert_eq!(response.status(), axum::http::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("180"),
            "限流响应必须带 Retry-After"
        );
    }

    #[test]
    fn errors_without_cooldown_have_no_retry_after() {
        let err = ApiError::openai(AppError::Upstream {
            message: "上游返回 500".to_string(),
            code: "upstream_error".to_string(),
            retryable: true,
            status: 502,
            retry_after: None,
        });
        assert!(
            err.into_response()
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .is_none(),
            "不是冷却类失败就不该给等待时间"
        );
    }

    #[test]
    fn anthropic_payload_shape() {
        let err = ApiError::anthropic(AppError::Internal(anyhow::anyhow!("boom")));
        let body = err.payload();
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "api_error", "5xx 应为 api_error");
        assert_eq!(body["error"]["message"], "boom");
    }

    #[test]
    fn admin_payload_shape() {
        let err = ApiError::admin(AppError::Forbidden {
            message: "需要管理员权限".to_string(),
        });
        let body = err.payload();
        assert_eq!(body["detail"]["message"], "需要管理员权限");
        assert_eq!(body["detail"]["code"], "permission_denied");
        assert_eq!(body["detail"]["type"], "permission_error");
    }

    #[test]
    fn not_found_code_can_be_overridden() {
        assert_eq!(AppError::not_found("x").error_code(), "bad_request");
        let coded = AppError::not_found_coded("模型 x 不存在", "model_not_found");
        assert_eq!(coded.status(), 404);
        assert_eq!(coded.error_code(), "model_not_found");
        assert_eq!(coded.error_type(), "invalid_request_error");
    }

    #[test]
    fn status_codes_map_correctly() {
        assert_eq!(AppError::invalid("x").status(), 400);
        assert_eq!(AppError::unauthorized("x").status(), 401);
        assert_eq!(
            AppError::Forbidden {
                message: "x".into()
            }
            .status(),
            403
        );
        assert_eq!(AppError::not_found("x").status(), 404);
        assert_eq!(
            AppError::RateLimited {
                message: "x".into(),
                retry_after: Some(5)
            }
            .status(),
            429
        );
        assert_eq!(
            AppError::Timeout { stage: "sse" }.status(),
            504
        );
        assert_eq!(AppError::Internal(anyhow::anyhow!("x")).status(), 500);
    }
}
