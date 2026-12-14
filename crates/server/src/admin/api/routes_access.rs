use super::*;

pub(super) fn dispatch(app: &AdminAppState, req: &HttpRequest) -> Option<HttpResponse> {
    let method = req.method.as_str();
    let path = req.path.as_str();

    Some(match (method, path) {
        ("GET", "/api/tunnels") => {
            HttpResponse::json(200, &json!({ "tunnels": app.core.fleet.list_tunnels() }))
        }
        ("DELETE", p) if p.starts_with("/api/tunnels/") => {
            let id = p.trim_start_matches("/api/tunnels/");
            if app.core.fleet.close_tunnel(id, "closed by admin") {
                HttpResponse::json(200, &json!({ "ok": true }))
            } else {
                HttpResponse::error_json(404, "no such tunnel")
            }
        }
        _ => return None,
    })
}
