"""Offline Chrome tests. Set RUNVIL_CONSOLE_BIN to test the compiled Agent too."""

import json
import os
import subprocess
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

from playwright.sync_api import expect, sync_playwright


class ConsoleTest(unittest.TestCase):
    def setUp(self):
        runtime = sync_playwright().start()
        self.addCleanup(runtime.stop)
        browser = runtime.chromium.launch(channel="chrome")
        self.addCleanup(browser.close)
        self.page = browser.new_page()
        self.page.set_default_timeout(3000)
        self.providers = [self.provider("alpha")]
        self.roles = {}
        self.mcp_servers = []
        self.config_usage = {"used_bytes": 120, "limit_bytes": 2560}
        self.local_service = {
            "installed": True,
            "running": True,
            "port": 8190,
            "mcp_url": "http://127.0.0.1:8190/mcp",
            "mcp_snippet": '{\n  "mcpServers": {\n    "runvil": {\n      "url": "http://127.0.0.1:8190/mcp"\n    }\n  }\n}',
        }
        self.done_requests = 0
        self.page.add_init_script("window.close = () => {};")
        self.page.route("**/*", self.respond)
        self.page.goto("http://console.test/")

    def respond(self, route):
        url = route.request.url
        if url.endswith("/api/status"):
            route.fulfill(json={"providers": self.providers, "roles": self.roles, "focus": "alpha",
                                "storage_label": "Memory", "config_usage": self.config_usage,
                                "mcp_servers": self.mcp_servers, "mcp_override_active": False,
                                "local_service": self.local_service})
        elif url.endswith("/api/done"):
            self.done_requests += 1
            route.fulfill(json={"ok": True})
        elif url.endswith("/api/credentials/alpha"):
            route.fulfill(json={"status": self.providers[0], "stored_in": "Memory"})
        elif url.endswith("/api/roles"):
            updates = route.request.post_data_json["updates"]
            self.roles = {k: v for k, v in updates.items() if v}
            route.fulfill(json={"roles": self.roles})
        elif url.endswith("/api/custom-endpoints"):
            provider = self.provider(route.request.post_data_json["id"])
            self.providers.append(provider)
            route.fulfill(json={"status": provider})
        elif url.endswith("/api/models"):
            models = getattr(self, "discovered_models", [
                {"display_name": "Example", "error": "Unavailable"}
            ])
            route.fulfill(json={"providers": models})
        elif url.endswith("/api/mcp-servers/verify"):
            route.fulfill(json={"outcome": {"status": "valid", "message": "Endpoint answered. Tools not checked."}, "warnings": []})
        elif "/api/mcp-servers" in url:
            if route.request.method == "POST":
                body = route.request.post_data_json
                srv = {"name": body["name"], "spec": {k: v for k, v in body.items() if k not in ("name", "headers", "env")},
                       "secret_hints": {}, "source": "memory", "saved_for_other_target": False, "warnings": []}
                if body["transport"] == "remote":
                    srv["spec"]["header_keys"] = [h["key"] for h in body.get("headers", [])]
                    srv["secret_hints"] = {h["key"]: "••••" for h in body.get("headers", []) if h.get("value")}
                else:
                    srv["spec"]["env_keys"] = [e["key"] for e in body.get("env", [])]
                self.mcp_servers.append(srv)
                route.fulfill(json={"stored_in": "Memory", "settings_stored_in": "Memory", "server": srv})
            elif route.request.method == "PUT":
                name = url.split("name=")[1]
                body = route.request.post_data_json
                srv = next(s for s in self.mcp_servers if s["name"] == name)
                limits = body.get("limits", srv["spec"].get("limits"))
                srv["spec"] = {k: v for k, v in body.items() if k not in ("headers", "env", "limits")}
                if limits:
                    srv["spec"]["limits"] = limits
                if body["transport"] == "remote":
                    srv["spec"]["header_keys"] = [h["key"] for h in body.get("headers", [])]
                    srv["secret_hints"] = {h["key"]: "••••" for h in body.get("headers", []) if h.get("value")}
                else:
                    srv["spec"]["env_keys"] = [e["key"] for e in body.get("env", [])]
                route.fulfill(json={"stored_in": "Memory", "settings_stored_in": "Memory", "server": srv})
            elif route.request.method == "PATCH":
                name = url.split("name=")[1]
                srv = next(s for s in self.mcp_servers if s["name"] == name)
                srv["spec"]["enabled"] = route.request.post_data_json["enabled"]
                route.fulfill(json={"stored_in": "Memory", "server": srv})
            elif route.request.method == "DELETE":
                name = url.split("name=")[1]
                self.mcp_servers = [s for s in self.mcp_servers if s["name"] != name]
                route.fulfill(json={"removed": True})
            else:
                route.fulfill(json={"override_active": False, "servers": self.mcp_servers})
        elif "/api/mcp-registry" in url:
            route.fulfill(json={
                "entries": [{
                    "name": "ai.example/github",
                    "title": "Example GitHub",
                    "description": "Search repositories",
                    "version": "1.0.0",
                    "choices": [{
                        "kind": "remote",
                        "label": "Streamable HTTP",
                        "detail": "https://api.example.test/mcp",
                        "draft": {
                            "suggested_name": "github",
                            "transport": "remote",
                            "url": "https://api.example.test/mcp",
                            "args": [],
                            "inputs": [{"key": "Authorization", "is_required": True, "is_secret": True}],
                            "requires_manual_review": False,
                        }
                    }]
                }],
                "next_cursor": None,
                "skipped": 0,
            })
        elif url == "http://console.test/":
            route.fulfill(path=Path(__file__).parents[1] / "src/ui.html")
        elif url == "http://console.test/mcp.js":
            route.fulfill(content_type="text/javascript", path=Path(__file__).parents[1] / "src/mcp.js")
        elif url == "http://console.test/registry.js":
            route.fulfill(content_type="text/javascript", path=Path(__file__).parents[1] / "src/registry.js")
        elif url == "http://console.test/icon.png":
            route.fulfill(content_type="image/png", path=Path(__file__).parents[5] / "icons/icon-64.png")
        elif url == "http://console.test/favicon.ico":
            route.fulfill(content_type="image/x-icon", path=Path(__file__).parents[5] / "icons/favicon.ico")
        else:
            route.abort()

    @staticmethod
    def provider(name):
        return {"id": name, "category": "local", "display_name": name.title(),
                "key_env": "API_KEY", "url_env": "URL", "source": "unset",
                "effective_base_url": "https://example.test/v1"}

    def assert_focused(self, name):
        row = self.page.locator("#row-" + name)
        self.assertEqual(row.locator(".row-summary").get_attribute("aria-expanded"), "true")
        row.locator("input.rv-input--secret:focus").wait_for()

    def test_server_focus(self):
        self.assert_focused("alpha")

    def submit_endpoint(self, name):
        self.page.locator("#addCustomTopBtn").click()
        self.page.locator("#custId").fill(name)
        self.page.locator("#custUrl").fill("https://beta.test/v1")
        self.page.locator("#saveCustomBtn").click()

    def create_endpoint(self, name="beta"):
        self.submit_endpoint(name)
        self.assert_focused(name)

    def hold_request(self, path):
        held = []
        self.page.route("**/api/" + path, held.append, times=1)
        return held

    def save_pair(self):
        self.page.locator("#row-alpha .rv-input").fill("https://alpha.test/v1")
        self.page.locator("#row-alpha .rv-input--secret").fill("test-only")
        self.page.get_by_role("button", name="Save", exact=True).click()

    def click_done_while_saving(self, selector="#doneTopBtn"):
        self.page.locator(selector).click()
        for button in ["#doneTopBtn", "#doneSidebarBtn"]:
            expect(self.page.locator(button)).to_be_disabled()
        self.assertEqual(self.done_requests, 0)

    def assert_closed(self):
        expect(self.page.locator("body")).to_contain_text("Console closed.")
        self.assertEqual(self.done_requests, 1)

    def test_immediate_done_waits_for_save_and_refresh(self):
        self.assert_focused("alpha")
        save = self.hold_request("credentials/alpha")
        status = self.hold_request("status")
        self.save_pair()
        self.click_done_while_saving()
        self.assertEqual(save[0].request.post_data_json, {
            "value": "test-only", "base_url": "https://alpha.test/v1", "verify": True,
        })
        with self.page.expect_request("**/api/status"):
            self.respond(save[0])
        expect(self.page.locator("#doneTopBtn")).to_be_disabled()
        self.assertEqual(self.done_requests, 0)
        self.respond(status[0])
        self.assert_closed()

    def test_done_waits_for_roles_after_another_save(self):
        save = self.hold_request("credentials/alpha")
        roles = self.hold_request("roles")
        self.save_pair()
        self.page.locator('#navList [data-filter="roles"]').click()
        self.page.locator(".row-top .rv-badge").wait_for()
        self.page.locator(".row-controls input").first.fill("alpha/test")
        self.page.get_by_role("button", name="Save Default").click()
        self.click_done_while_saving("#doneSidebarBtn")
        self.respond(save[0])
        expect(self.page.locator("#toastStack")).to_contain_text("Saved Alpha")
        expect(self.page.locator(".row-controls input").first).to_have_value("alpha/test")
        self.assertEqual(self.done_requests, 0)
        self.respond(roles[0])
        self.assert_closed()

    def test_done_waits_for_custom_endpoint_after_modal_dismissal(self):
        custom = self.hold_request("custom-endpoints")
        self.submit_endpoint("beta")
        self.page.locator("#cancelCustomBtn").click()
        self.click_done_while_saving()
        self.respond(custom[0])
        self.assert_closed()

    def test_failed_save_keeps_drafts_and_allows_retry(self):
        save = self.hold_request("credentials/alpha")
        self.save_pair()
        self.click_done_while_saving()
        save[0].fulfill(status=400, json={"error": "Unable to store key"})
        expect(self.page.locator("#toastStack")).to_contain_text("Unable to store key")
        expect(self.page.locator("#doneTopBtn")).to_be_enabled()
        expect(self.page.locator("#row-alpha .rv-input--secret")).to_have_value("test-only")
        expect(self.page.locator("#row-alpha .rv-input")).to_have_value("https://alpha.test/v1")
        expect(self.page.locator(".rv-toast--ok")).to_have_count(0)
        self.assertEqual(self.done_requests, 0)
        self.page.locator("#row-alpha .rv-input--secret").press("Enter")
        expect(self.page.locator(".rv-toast--ok")).to_contain_text("Saved Alpha")
        self.page.locator("#doneTopBtn").click()
        self.assert_closed()

    def test_verification_error_before_done_requires_acknowledgment(self):
        save = self.hold_request("credentials/alpha")
        self.save_pair()
        expect(self.page.locator("#row-alpha .rv-input--secret")).to_be_disabled()
        save[0].fulfill(json={
            "status": self.providers[0], "stored_in": "Memory",
            "verify": {"status": "invalid_credentials", "message": "Key rejected"},
        })
        expect(self.page.locator("#toastStack")).to_contain_text("Key rejected")
        self.page.locator("#doneTopBtn").click()
        expect(self.page.locator("#toastStack")).to_contain_text("click Done again")
        expect(self.page.locator(".rv-toast--ok")).to_have_count(0)
        self.assertEqual(self.done_requests, 0)
        self.page.locator("#doneTopBtn").click()
        self.assert_closed()

    def test_failed_done_keeps_console_open(self):
        self.assert_focused("alpha")
        self.page.route("**/api/done", lambda route: route.fulfill(
            status=500, json={"error": "Shutdown failed"}), times=1)
        self.page.locator("#doneSidebarBtn").click()
        expect(self.page.locator(".rv-toast--danger")).to_have_text("Shutdown failed")
        expect(self.page.locator("#doneTopBtn")).to_be_enabled()
        expect(self.page.locator("body")).not_to_contain_text("Credentials saved")
        self.page.locator("#doneTopBtn").click()
        self.assert_closed()

    def test_provider_id_matching_object_property(self):
        self.create_endpoint("constructor")

    def test_custom_focus(self):
        self.create_endpoint()

    def test_custom_focus_from_filtered_roles(self):
        self.page.locator("#searchInput").fill("alpha")
        self.page.locator('#navList [data-filter="roles"]').click()
        self.page.locator(".row-top .rv-badge").wait_for()
        self.create_endpoint()

    def test_role_and_discovery_headers(self):
        self.page.locator('#navList [data-filter="roles"]').click()
        self.page.locator(".row-top .rv-badge").wait_for()
        for selector in [".row-top", ".row-identity"]:
            headers = self.page.locator(selector)
            self.assertGreater(headers.count(), 1)
            for header in headers.all():
                layout = header.evaluate("""el => {
                    const {display, alignItems} = getComputedStyle(el);
                    return [display, alignItems];
                }""")
                self.assertEqual(layout, ["flex", "center"])

    def test_config_usage_thresholds(self):
        cases = [
            (0, "config-usage--ok"),
            (1279, "config-usage--ok"),
            (1280, "config-usage--warn"),
            (2303, "config-usage--warn"),
            (2304, "config-usage--crit"),
            (2560, "config-usage--crit"),
            (3000, "config-usage--crit"),
        ]
        for used, expected_cls in cases:
            self.config_usage = {"used_bytes": used, "limit_bytes": 2560}
            self.page.goto("http://console.test/")
            badge = self.page.locator("#configUsage")
            expect(badge).to_contain_text(f"{used:,} / 2,560 bytes")
            self.assertIn(expected_cls, badge.get_attribute("class"))

    def test_registry_review_cancel_and_save_flow(self):
        self.page.locator('#navList [data-filter="registry"]').click()
        self.page.locator("#registrySearchInput").fill("github")
        self.page.get_by_role("button", name="Search", exact=True).click()
        review_btn = self.page.get_by_role("button", name="Review & Add", exact=True)
        expect(review_btn).to_be_visible()
        review_btn.click()
        expect(self.page.locator("#mcpModal")).to_be_visible()
        self.page.locator("#cancelMcpBtn").click()
        expect(self.page.locator("#mcpModal")).to_be_hidden()
        expect(review_btn).to_be_focused()
        review_btn.click()
        self.page.locator("#testMcpBtn").click()
        expect(self.page.locator("#mcpModalProbe")).to_contain_text("Tools not checked")
        self.page.locator("#saveMcpBtn").click()
        expect(self.page.locator("#sectionHeading")).to_have_text("MCP Servers")
        expect(self.page.locator('[data-mcp-name="github"]')).to_be_visible()
        self.assertNotIn("limits", self.mcp_servers[0]["spec"])
        # Disable keeps row visible with Disabled label.
        self.page.get_by_role("button", name="Disable", exact=True).click()
        expect(self.page.locator('[data-mcp-name="github"]')).to_contain_text("Disabled")
        # Delete removes row.
        self.page.get_by_role("button", name="Delete", exact=True).click()
        expect(self.page.locator('[data-mcp-name="github"]')).to_have_count(0)

    def test_discovered_models_routes_top12_assign_and_remove(self):
        openai_models = []
        for i in range(15):
            openai_models.append({"slug": f"openai/gpt-{15 - i}", "model_id": f"gpt-{15 - i}"})
            openai_models.append({"slug": f"openai-responses/gpt-{15 - i}", "model_id": f"gpt-{15 - i}"})
        self.discovered_models = [
            {"provider_id": "openai", "display_name": "OpenAI", "models": openai_models, "error": None}
        ]
        self.page.locator('button.nav-item[data-filter="roles"]').click()
        expect(self.page.locator("#count-roles")).to_have_text("Unset")
        expect(self.page.locator(".role-row")).to_have_count(1)
        self.page.get_by_role("button", name="Refresh Live Models").click()
        card = self.page.locator('[data-model-provider="openai"]')
        expect(card).to_be_visible()
        # Defaults to Responses route and top 12 models.
        expect(card.locator('[data-route="openai-responses"]')).to_have_class("model-route-btn is-active")
        expect(card.locator(".model-cell")).to_have_count(12)
        expect(card.locator(".model-cell").first).to_contain_text("openai-responses/gpt-15")
        # Show all expands to 15 on this route (not 30 combined).
        card.locator('[data-toggle-models="openai"]').click()
        expect(card.locator(".model-cell")).to_have_count(15)
        # Assign older model as global default via popover; stays green and visible even when collapsed.
        card.locator('[data-model-slug="openai-responses/gpt-1"]').click()
        card.locator('.model-popover [data-role-action="default"]').click()
        expect(card.locator('[data-model-slug="openai-responses/gpt-1"]')).to_have_class("model-cell is-assigned")
        card.locator('[data-toggle-models="openai"]').click()
        expect(card.locator('[data-model-slug="openai-responses/gpt-1"]')).to_be_visible()
        expect(card.locator('[data-model-slug="openai-responses/gpt-1"]')).to_contain_text("default")
        self.page.get_by_role("button", name="Save Default").click()
        expect(self.page.locator("#count-roles")).to_have_text("Set")
        # Remove default via popover toggle.
        card.locator('[data-model-slug="openai-responses/gpt-1"]').click()
        card.locator('.model-popover [data-role-action="default"]').click()
        expect(card.locator('[data-model-slug="openai-responses/gpt-1"]')).to_have_count(0)
        # Switch route tab to Chat Completions.
        card.locator('[data-route="openai"]').click()
        expect(card.locator(".model-cell").first).to_contain_text("openai/gpt-15")

    def test_discovered_models_refresh_after_provider_save(self):
        self.discovered_models = [
            {"provider_id": "alpha", "display_name": "Alpha", "models": [], "error": "404 Not Found"}
        ]
        self.page.locator('button.nav-item[data-filter="roles"]').click()
        expect(self.page.locator("body")).to_contain_text("404 Not Found")

        self.discovered_models = [
            {
                "provider_id": "alpha",
                "display_name": "Alpha",
                "models": [{"slug": "alpha/model-1", "model_id": "model-1"}],
                "error": None,
            }
        ]
        self.page.locator('button.nav-item[data-filter="all"]').click()
        self.save_pair()
        expect(self.page.locator("#toastStack")).to_contain_text("Saved Alpha")

        self.page.locator('button.nav-item[data-filter="roles"]').click()
        expect(self.page.locator('[data-model-slug="alpha/model-1"]')).to_be_visible()
        expect(self.page.locator("body")).not_to_contain_text("404 Not Found")

    def test_compact_nav_visible_below_760px(self):
        self.page.set_viewport_size({"width": 640, "height": 800})
        expect(self.page.locator("#compactNav")).to_be_visible()
        expect(self.page.locator("#compactConfigUsage")).to_be_visible()
        self.page.locator('#compactNav [data-filter="mcp"]').click()
        expect(self.page.locator("#sectionHeading")).to_have_text("MCP Servers")

    def test_local_service_card_renders_and_copies_snippet(self):
        self.page.add_init_script(
            "window.__copied = ''; Object.defineProperty(navigator, 'clipboard', "
            "{ value: { writeText: async (text) => { window.__copied = text; } }, configurable: true });"
        )
        self.page.goto("http://console.test/")
        self.page.locator('button.nav-item[data-filter="mcp"]').click()
        card = self.page.locator("#localServiceCard")
        expect(card).to_be_visible()
        expect(card).to_contain_text("Local Runvil Service")
        expect(card).to_contain_text("Running")
        expect(card).to_contain_text("Installed")
        expect(card).to_contain_text("http://127.0.0.1:8190/mcp")
        snippet = self.page.locator("#localServiceSnippet").inner_text()
        parsed = json.loads(snippet)
        self.assertEqual(list(parsed["mcpServers"].keys()), ["runvil"])
        self.assertEqual(parsed["mcpServers"]["runvil"]["url"], "http://127.0.0.1:8190/mcp")
        self.page.locator("#copyLocalServiceBtn").click()
        self.page.wait_for_function("window.__copied.includes('http://127.0.0.1:8190/mcp')")
        expect(self.page.locator("#copyLocalServiceBtn")).to_have_attribute("aria-label", "Copied")
        card_box = card.bounding_box()
        btn_box = self.page.locator("#copyLocalServiceBtn").bounding_box()
        self.assertIsNotNone(card_box)
        self.assertIsNotNone(btn_box)
        self.assertGreater(btn_box["y"], card_box["y"])
        self.assertLess(btn_box["x"] + btn_box["width"], card_box["x"] + card_box["width"])
        self.assertGreater(btn_box["x"], card_box["x"] + card_box["width"] / 2)
        expect(self.page.locator("#copyLocalServiceBtn svg")).to_be_visible()

    def test_mcp_limits_save_edit_and_reset(self):
        self.page.locator('#navList [data-filter="mcp"]').click()
        self.page.locator("#addMcpTopBtn").click()
        modal = self.page.locator("#mcpModal")
        modal.get_by_label("Server name").fill("notes")
        modal.get_by_label("Endpoint URL").fill("https://example.test/notes")
        expect(modal.get_by_label("Startup timeout")).to_be_hidden()
        modal.locator(".mcp-limits summary").press("Enter")
        for field in modal.get_by_role("spinbutton").all():
            expect(field).to_have_value("")
        modal.get_by_label("Startup timeout").fill("45")
        modal.get_by_label("Max concurrent calls").fill("3")
        modal.get_by_label("Queue capacity").fill("0")
        self.page.locator("#saveMcpBtn").click()
        row = self.page.locator('[data-mcp-name="notes"]')
        save = row.get_by_role("button", name="Save", exact=True)
        expect(save).to_be_disabled()
        limits = {"startupTimeout": 45, "maxConcurrentCalls": 3, "queueCapacity": 0}
        self.assertEqual(self.mcp_servers[0]["spec"]["limits"], limits)
        expect(row.get_by_label("Queue capacity")).to_have_value("0")

        # Pasting unrelated settings into the drawer must preserve saved limits.
        self.page.locator("#mcpPasteInput").fill('{"notes":{"url":"https://example.test/new"}}')
        self.page.locator("#mcpPasteParseBtn").click()
        expect(row.get_by_label("Startup timeout")).to_have_value("45")
        with self.page.expect_request("**/api/mcp-servers?name=notes") as update:
            save.click()
        self.assertNotIn("limits", update.value.post_data_json)
        expect(row.locator(".mcp-summary")).to_contain_text("https://example.test/new")
        expect(row.get_by_label("Queue capacity")).to_have_value("0")

        row.get_by_label("Startup timeout").fill("")
        row.get_by_label("Call timeout").fill("61")
        with self.page.expect_request("**/api/mcp-servers?name=notes") as update:
            save.click()
        self.assertEqual(update.value.post_data_json["limits"],
                         {"callTimeout": 61, "maxConcurrentCalls": 3, "queueCapacity": 0})
        expect(save).to_be_disabled()
        row.get_by_role("button", name="Reset to defaults").click()
        with self.page.expect_request("**/api/mcp-servers?name=notes") as reset:
            save.click()
        self.assertEqual(reset.value.post_data_json["limits"], {})
        expect(row.get_by_label("Call timeout")).to_be_hidden()
        row.locator(".mcp-limits summary").click()
        expect(row.get_by_label("Call timeout")).to_have_value("")
        expect(row.get_by_label("Queue capacity")).to_have_value("")
        expect(save).to_be_disabled()

    def test_mcp_limit_ranges_and_queue_dependency(self):
        self.page.locator('#navList [data-filter="mcp"]').click()
        self.page.locator("#addMcpTopBtn").click()
        modal = self.page.locator("#mcpModal")
        modal.get_by_label("Server name").fill("notes")
        modal.get_by_label("Endpoint URL").fill("https://example.test/notes")
        modal.locator(".mcp-limits summary").click()
        save = self.page.locator("#saveMcpBtn")
        for label, low, high in [
            ("Startup timeout", 1, 86400), ("Call timeout", 1, 86400),
            ("Max concurrent calls", 1, 65535), ("Queue capacity", 0, 65535),
            ("Max result size", 1, 16777216),
        ]:
            field = modal.get_by_label(label)
            for value in [low - 1, high + 1, 1.5]:
                field.fill(str(value))
                expect(field).to_have_attribute("aria-invalid", "true")
                expect(save).to_be_disabled()
            for value in [low, high]:
                field.fill(str(value))
                expect(save).to_be_enabled()
        modal.get_by_label("Queue capacity").fill("0")
        modal.get_by_label("Max concurrent calls").fill("")
        expect(modal.locator(".mcp-feedback:visible")).to_contain_text("Set max concurrent calls")
        expect(save).to_be_disabled()
        expect(self.page.locator("#testMcpBtn")).to_be_disabled()
        modal.get_by_label("Transport").select_option("local")
        modal.get_by_label("Executable").fill("notes.exe")
        expect(save).to_be_disabled()
        modal.get_by_label("Max concurrent calls").fill("1")
        expect(save).to_be_enabled()
        expect(modal.get_by_label("Queue capacity")).to_have_value("0")
        self.page.set_viewport_size({"width": 375, "height": 800})
        self.assertTrue(modal.locator(".rv-dialog-body").evaluate("el => el.scrollWidth <= el.clientWidth"))

    def test_mcp_paste_limits_and_reject_invalid_entries(self):
        self.page.locator('#navList [data-filter="mcp"]').click()
        paste = self.page.locator("#mcpPasteInput")
        parse = self.page.locator("#mcpPasteParseBtn")
        paste.fill('{"command":"notes.exe","callTimeout":"private-value"}')
        parse.click()
        error = self.page.locator("#mcpPasteError")
        expect(error).to_contain_text("Call timeout")
        expect(error).not_to_contain_text("private-value")
        paste.fill(json.dumps({"mcpServers": {
            "local": {"command": "notes.exe", "maxConcurrentCalls": 2, "queueCapacity": 0},
            "remote": {"url": "https://example.test/mcp", "callTimeout": 900, "maxResultBytes": 500},
            "bad-queue": {"command": "notes.exe", "queueCapacity": 0},
            "bad-timeout": {"url": "https://example.test/bad", "startupTimeout": 86401},
            "bad-type": {"command": "bad.exe", "maxConcurrentCalls": True},
        }}))
        parse.click()
        preview = self.page.locator("#mcpPastePreview")
        for name in ["bad-queue", "bad-timeout", "bad-type"]:
            expect(preview.get_by_role("checkbox", name=name)).to_be_disabled()
        self.page.locator("#mcpPasteImportBtn").click()
        expect(self.page.locator("[data-mcp-name]")).to_have_count(2)
        self.assertEqual(self.mcp_servers[0]["spec"]["limits"], {"maxConcurrentCalls": 2, "queueCapacity": 0})
        self.assertEqual(self.mcp_servers[1]["spec"]["limits"], {"callTimeout": 900, "maxResultBytes": 500})
        row = self.page.locator('[data-mcp-name="local"]')
        row.locator(".mcp-summary").click()
        expect(row.get_by_label("Queue capacity")).to_have_value("0")
        row.get_by_label("Max concurrent calls").fill("")
        expect(row.get_by_role("button", name="Save", exact=True)).to_be_disabled()

    def test_paste_json_single_tolerant_and_multi_import(self):
        self.page.locator('button.nav-item[data-filter="mcp"]').click()
        expect(self.page.locator("#sectionHeading")).to_have_text("MCP Servers")
        paste = self.page.locator("#mcpPasteInput")

        # 1. Invalid JSON reports an error without echoing secrets.
        paste.fill('{not valid: "Bearer super-secret-xyz"')
        self.page.locator("#mcpPasteParseBtn").click()
        expect(self.page.locator("#mcpPasteError")).to_be_visible()
        self.assertNotIn("super-secret-xyz", self.page.locator("#mcpPasteError").inner_text())

        # 2. Single entry missing outer braces and with trailing commas opens prefilled modal.
        paste.fill('"wg21-papers": {\n  "url": "https://wg21.org/mailing/mcp",\n  "headers": {\n    "Authorization": "Bearer tok-abc",\n  },\n},')
        self.page.locator("#mcpPasteParseBtn").click()
        expect(self.page.locator("#mcpModal")).to_be_visible()
        expect(self.page.locator("#mcpModalTitle")).to_contain_text("wg21-papers")
        expect(self.page.locator("#mcpModal .mcp-kv-key")).to_have_value("Authorization")
        self.page.locator("#saveMcpBtn").click()
        expect(self.page.locator('[data-mcp-name="wg21-papers"]')).to_be_visible()

        # 3. Single entry matching an existing server opens its drawer with pasted values.
        paste.fill('{"wg21-papers": {"url": "https://wg21.org/mailing/mcp/", "headers": {"Authorization": "Bearer tok-new"}}}')
        self.page.locator("#mcpPasteParseBtn").click()
        row = self.page.locator('[data-mcp-name="wg21-papers"]')
        expect(row.locator('input[type="url"]')).to_have_value("https://wg21.org/mailing/mcp/")
        row.get_by_role("button", name="Save", exact=True).click()
        expect(self.page.locator('[data-mcp-name="wg21-papers"]')).to_contain_text("https://wg21.org/mailing/mcp/")

        # 4. Multi-entry mcp.json previews keys only (no secret values), skips existing by default, and imports new.
        paste.fill('{"mcpServers": {"wg21-papers": {"url": "https://wg21.org/mailing/mcp/"}, "local-tool": {"command": "tool.exe", "args": ["--stdio",], "env": {"API_KEY": "secret-val-99",},},}}')
        self.page.locator("#mcpPasteParseBtn").click()
        preview = self.page.locator("#mcpPastePreview")
        expect(preview).to_be_visible()
        expect(preview).to_contain_text("wg21-papers")
        expect(preview).to_contain_text("Update")
        expect(preview).to_contain_text("local-tool")
        expect(preview).to_contain_text("API_KEY")
        self.assertNotIn("secret-val-99", preview.inner_text())
        expect(self.page.locator("#mcpPasteImportBtn")).to_have_text("Import selected (1)")
        self.page.locator("#mcpPasteImportBtn").click()
        expect(self.page.locator('[data-mcp-name="local-tool"]')).to_be_visible()

        # 4b. Only one row stays open, no Configure/Close text, Add header aligns under Remove, and row click toggles anywhere.
        wg_row = self.page.locator('[data-mcp-name="wg21-papers"]')
        lt_row = self.page.locator('[data-mcp-name="local-tool"]')
        expect(wg_row.locator(".mcp-summary")).not_to_contain_text("Configure")
        expect(wg_row.locator(".mcp-summary")).not_to_contain_text("Close")
        expect(wg_row.locator(".row-drawer")).to_be_visible()
        rm_box = wg_row.locator(".mcp-kv-rm").bounding_box()
        add_box = wg_row.locator(".mcp-kv-add").bounding_box()
        self.assertIsNotNone(rm_box)
        self.assertIsNotNone(add_box)
        self.assertAlmostEqual(rm_box["width"], add_box["width"], delta=1.5)
        self.assertAlmostEqual(rm_box["x"], add_box["x"], delta=1.5)
        lt_row.locator(".mcp-summary").click()
        expect(lt_row.locator(".row-drawer")).to_be_visible()
        expect(wg_row.locator(".row-drawer")).to_have_count(0)
        lt_row.locator(".mcp-summary").click()
        expect(lt_row.locator(".row-drawer")).to_have_count(0)

        # 4c. Placeholder omits wg21-papers, Paste JSON sits below the list, and clean Save stays disabled.
        self.assertNotIn("wg21-papers", paste.get_attribute("placeholder") or "")
        list_box = wg_row.bounding_box()
        paste_box = paste.bounding_box()
        self.assertIsNotNone(list_box)
        self.assertIsNotNone(paste_box)
        self.assertGreater(paste_box["y"], list_box["y"])
        wg_row.locator(".mcp-summary").click()
        expect(wg_row.get_by_role("button", name="Save", exact=True)).to_be_disabled()
        expect(wg_row.get_by_role("button", name="Save", exact=True)).to_have_class("rv-btn rv-btn--save-idle")
        url_box = wg_row.locator('input[type="url"]').bounding_box()
        self.assertIsNotNone(url_box)
        self.assertGreaterEqual(url_box["height"], 32)
        wg_row.locator(".mcp-summary").click()

        # 4d. target_error renders red and stays visible inside the expanded drawer.
        self.mcp_servers[1]["target_error"] = "MCP command was not found on PATH"
        self.page.reload()
        self.page.locator('button.nav-item[data-filter="mcp"]').click()
        err_row = self.page.locator('[data-mcp-name="local-tool"]')
        expect(err_row.locator(".rv-led--red")).to_be_visible()
        expect(err_row.locator(".rv-badge--danger")).to_have_text("Error")
        err_row.locator(".mcp-summary").click()
        expect(err_row.locator(".row-drawer .probe-msg--err")).to_contain_text("MCP command was not found on PATH")

        # 5. Add MCP Server modal collapsible paste-to-fill populates fields in place.
        self.page.locator("#addMcpTopBtn").click()
        self.page.locator("#mcpModal .mcp-paste-summary").click()
        self.page.locator("#mcpModal .mcp-paste-details textarea").fill(
            '"docs": {"url": "https://docs.example.test/mcp", "startupTimeout": 15,}')
        self.page.locator("#mcpModal .mcp-paste-details").get_by_role("button", name="Fill fields").click()
        expect(self.page.locator("#mcpModal input.mcp-name-input")).to_have_value("docs")
        expect(self.page.locator('#mcpModal input[type="url"]')).to_have_value("https://docs.example.test/mcp")
        expect(self.page.locator("#mcpModal").get_by_label("Startup timeout")).to_have_value("15")


@unittest.skipUnless(os.environ.get("RUNVIL_CONSOLE_BIN"), "requires a local Agent build")
class CatalogTest(unittest.TestCase):
    """Use the compiled Agent, an isolated vault and loopback servers."""

    def setUp(self):
        self.binary = Path(os.environ["RUNVIL_CONSOLE_BIN"]).resolve(strict=True)
        self.env = {k: v for k, v in os.environ.items()
                    if k.upper() in {"SYSTEMROOT", "PATH", "TMP", "TEMP", "WINDIR"}}
        self.env["RUNVIL_CREDENTIALS_DIR"] = self.enterContext(tempfile.TemporaryDirectory())
        runtime = self.enterContext(sync_playwright())
        self.browser = runtime.chromium.launch(channel="chrome")
        self.addCleanup(self.browser.close)

    def open_console(self):
        server = subprocess.Popen([self.binary, "auth", "--no-open", "--focus", "hf"],
                                  env=self.env, stderr=subprocess.PIPE, text=True)
        self.addCleanup(server.stderr.close)
        self.addCleanup(server.wait, timeout=5)
        self.addCleanup(server.terminate)
        self.assertIn("listening at", server.stderr.readline())
        page = self.browser.new_page()
        page.set_default_timeout(5000)
        page.goto(server.stderr.readline().strip())
        return page, server

    def test_mcp_limit_survives_restart_and_reset(self):
        calls = []

        class Notes(BaseHTTPRequestHandler):
            def do_GET(self):
                # Keep the background embedding lookup on this loopback fixture.
                self.send_response(404)
                self.end_headers()

            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                method = request["method"]
                if method == "server/discover":
                    result = {"resultType": "complete", "supportedVersions": ["2026-07-28"],
                              "capabilities": {"tools": {}}, "ttlMs": 0, "cacheScope": "private",
                              "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "notes", "version": "1"}}}
                elif method == "tools/list":
                    result = {"tools": [{"name": "read", "description": "Read the note",
                                         "inputSchema": {"type": "object"}}]}
                elif method == "tools/call":
                    calls.append(request["params"]["name"])
                    result = {"content": [{"type": "text", "text": "hello"}]}
                else:
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                                             "result": result}).encode())

        notes = self.enterContext(HTTPServer(("127.0.0.1", 0), Notes))
        threading.Thread(target=notes.serve_forever, daemon=True).start()
        self.addCleanup(notes.shutdown)
        root = self.enterContext(tempfile.TemporaryDirectory())
        url = f"http://127.0.0.1:{notes.server_port}/mcp"
        env = dict(self.env, HOME=root, USERPROFILE=root, OPENAI_API_KEY="fixture",
                   RUNVIL_MODEL="openai/gpt-5", HF_ENDPOINT=url)

        def call():
            return subprocess.run([self.binary, "-", "--no-user-plugins", "--no-system-plugins"],
                                  check=False, env=env, cwd=root, text=True, capture_output=True, timeout=15,
                                  input="---\nrunvil: 0\nname: client\ndescription: Read\nuses: [mcp]\n---\n"
                                        "\n## Run\n\n```lua\nreturn tools.call('mcp/notes__read', {})\n```\n")

        page, server = self.open_console()
        page.locator('#navList [data-filter="mcp"]').click()
        page.locator("#addMcpTopBtn").click()
        modal = page.locator("#mcpModal")
        modal.get_by_label("Server name").fill("notes")
        modal.get_by_label("Endpoint URL").fill(url)
        modal.locator(".mcp-limits summary").click()
        modal.get_by_label("Max result size").fill("4")
        page.locator("#saveMcpBtn").click()
        expect(page.locator('[data-mcp-name="notes"]')).to_be_visible()
        page.locator("#doneTopBtn").click()
        self.assertEqual(server.wait(timeout=5), 0)
        limited = call()
        self.assertNotEqual(limited.returncode, 0)
        self.assertIn("MCP result exceeds 4 bytes", limited.stdout + limited.stderr)

        page, server = self.open_console()
        page.locator('#navList [data-filter="mcp"]').click()
        row = page.locator('[data-mcp-name="notes"]')
        row.locator(".mcp-summary").click()
        expect(row.get_by_label("Max result size")).to_have_value("4")
        row.get_by_role("button", name="Reset to defaults").click()
        row.get_by_role("button", name="Save", exact=True).click()
        page.locator("#doneTopBtn").click()
        self.assertEqual(server.wait(timeout=5), 0)
        default = call()
        self.assertEqual(default.returncode, 0, default.stderr)
        self.assertIn("hello", default.stdout)
        self.assertEqual(calls, ["read", "read"])

    def test_catalog_and_hub_credentials(self):
        binary, env = self.binary, self.env
        catalog = json.loads(subprocess.check_output(
            [binary, "auth", "status", "--json"], env=env, timeout=10))["providers"]
        requests = []

        class Hub(BaseHTTPRequestHandler):
            def do_GET(self):
                requests.append((self.path, self.headers.get("Authorization")))
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"name":"fixture","type":"user"}')

        hub = self.enterContext(HTTPServer(("127.0.0.1", 0), Hub))
        threading.Thread(target=hub.serve_forever, daemon=True).start()
        self.addCleanup(hub.shutdown)
        mirror = f"http://127.0.0.1:{hub.server_port}/hub"
        page, server = self.open_console()
        row = page.locator("#row-huggingface")
        expect(row.locator(".rv-input--secret")).to_be_focused()
        self.assertCountEqual(page.locator(".prov-title").all_text_contents(),
                              [p["display_name"] for p in catalog])
        page.locator('[data-filter="tools"]').click()
        expect(row).to_contain_text("HF_TOKEN")
        expect(row).to_contain_text("HF_ENDPOINT")
        expect(row.locator(".rv-input")).to_have_value("https://huggingface.co")
        expect(row.locator(".rv-link")).to_have_attribute(
            "href", "https://huggingface.co/settings/tokens")
        token = "hf_synthetic_test_1234"
        test = row.get_by_role("button", name="Test", exact=True)
        save = row.get_by_role("button", name="Save", exact=True)
        row.locator(".rv-input").fill("")
        row.locator(".rv-input--secret").fill(token)
        expect(test).to_be_disabled()
        expect(save).to_be_disabled()
        row.locator(".rv-input").fill(mirror)
        save.click()
        expect(row.locator(".rv-tag")).to_have_text("hf_…1234")
        expect(row.locator(".rv-input--secret")).to_have_value("")
        expect(row.locator(".probe-msg--ok")).to_be_visible()
        with page.expect_response("**/huggingface/verify"):
            test.click()
        self.assertEqual(requests, [("/hub/api/whoami-v2", "Bearer " + token)] * 2)
        row.locator(".rv-input").fill(mirror + "/other")
        expect(test).to_be_disabled()
        save.click()
        expect(row).to_contain_text("Saved for another URL")
        expect(row.locator(".rv-tag")).to_have_text("-")
        expect(row.locator(".probe-msg--ok")).to_have_count(0)
        expect(test).to_be_disabled()
        row.get_by_role("button", name="Remove", exact=True).click()
        expect(row).not_to_contain_text("Saved for another URL")
        expect(row.locator(".rv-input")).to_have_value(mirror + "/other")
        self.assertEqual(len(requests), 2)
        page.locator("#doneTopBtn").click()
        self.assertEqual(server.wait(timeout=5), 0)

        # Verification and persistence must agree even when HF_ENDPOINT
        # overrides a different saved URL for only the first invocation.
        subprocess.run([binary, "auth", "set", "hf", "--stdin", "--verify"],
                       env=dict(env, HF_ENDPOINT=mirror), check=True, timeout=10,
                       input=token + "\n", text=True, capture_output=True)
        subprocess.run([binary, "auth", "test", "hf"], env=env, check=True,
                       timeout=10, capture_output=True)
        self.assertEqual(requests, [("/hub/api/whoami-v2", "Bearer " + token)] * 4)
        models = subprocess.check_output(
            [binary, "models", "--provider", "hf", "--json"], env=env, timeout=10)
        self.assertEqual(json.loads(models), [])


if __name__ == "__main__":
    unittest.main()
