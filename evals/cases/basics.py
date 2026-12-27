"""Smoke cases that keep the harness itself honest."""
from harness import FULL_LOOP, case, check


@case("loop.up_status_run_down")
def _(box):
    """The daily loop works from nothing and `down` confirms it stopped everything."""
    path = box.project(toml=FULL_LOOP)
    box.stack("compile", cwd=path).ok()
    checks = box.stack("up", "--json", cwd=path).data["checks"]
    check({c["service"] for c in checks} == {"postgres", "web"}, f"checks: {checks}")
    check(box.stack("status", "--json", cwd=path).json["passed"], "status did not pass")
    check(box.stack("run", "query", cwd=path).ok().out.strip() == "1", "query did not reach the database")
    check(box.stack("down", "--json", cwd=path).data["confirmed"], "down was not confirmed")
