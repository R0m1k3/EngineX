"""Lancé dans la devbox pour un seul exercice de code du Tester."""
import json
import os
import sys
from importlib.metadata import version

events = []


def command(text, code):
    if text:
        events.append({"command": text[:4096], "exitCode": code})


def mini(key, url, ctx, task):
    import yaml
    from minisweagent import package_dir
    from minisweagent.agents.default import DefaultAgent
    from minisweagent.environments.local import LocalEnvironment
    from minisweagent.models.litellm_model import LitellmModel

    class Terminal(LocalEnvironment):
        def execute(self, action, *args, **kwargs):
            result = super().execute(action, *args, **kwargs)
            command(action.get("command"), result["returncode"])
            return result

    config = yaml.safe_load((package_dir / "config/mini.yaml").read_text())["agent"]
    config["step_limit"] = 100
    model = LitellmModel(model_name="openai/enginex", context_window=ctx,
                         model_kwargs={"api_key": key, "api_base": url, "num_retries": 0},
                         cost_tracking="ignore_errors")
    result = DefaultAgent(model, Terminal(), **config).run(task)
    return version("mini-swe-agent"), result.get("exit_status") == "Submitted"


def hands(key, url, ctx, task):
    from openhands.sdk import LLM, Agent, Conversation, Tool
    from openhands.tools.terminal import TerminalTool
    from openhands.tools.file_editor import FileEditorTool

    def observe(event):
        obs = getattr(event, "observation", None)
        if getattr(obs, "command", None) and hasattr(obs, "exit_code"):
            command(obs.command, obs.exit_code)
        elif getattr(obs, "command", None) in ("create", "str_replace", "insert", "undo_edit"):
            events.append({"edit": True})

    model = LLM(model="openai/enginex", api_key=key, base_url=url, usage_id="agent",
                max_input_tokens=ctx, native_tool_calling=True, num_retries=1)
    agent = Agent(llm=model, tools=[Tool(name=TerminalTool.name), Tool(name=FileEditorTool.name)])
    conversation = Conversation(agent=agent, workspace=os.getcwd(), callbacks=[observe],
                                max_iteration_per_run=100)
    try:
        conversation.send_message(task)
        conversation.run()
        ok = conversation.state.execution_status.value == "finished"
    finally:
        conversation.close()
    return version("openhands-sdk"), ok


def main():
    name, url, ctx, task = sys.argv[1:]
    key = os.environ.pop("ENGINEX_API_KEY")
    os.environ.update(LITELLM_LOCAL_MODEL_COST_MAP="True", MSWEA_SILENT_STARTUP="1",
                      OTEL_SDK_DISABLED="true", DO_NOT_TRACK="1")
    run = {"mini-swe-agent": mini, "openhands": hands}[name]
    ver, ok = run(key, url, int(ctx), task)
    return {"harness": name, "version": ver, "ok": ok, "events": events}


if __name__ == "__main__":
    # Aucun journal des SDK dans le flux lu par le serveur.
    out = os.dup(1)
    with open(os.devnull, "w") as null:
        os.dup2(null.fileno(), 1)
        os.dup2(null.fileno(), 2)
    try:
        report = main()
    except Exception as exc:
        report = {"error": type(exc).__name__}
    with os.fdopen(out, "w") as stream:
        json.dump(report, stream, ensure_ascii=False)
