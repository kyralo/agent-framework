"""Agent Kit Python SDK 打包配置。

用法：
    cd sdk-python
    python setup.py bdist_wheel        # 构建 wheel（自动编译 Rust 基座）
    pip install dist/agent_kit-*.whl  # 安装（内嵌基座二进制）

安装后用户不再需要 Rust 工具链：
    from agentkit import AgentKit, PluginRuntime, OpenAIAdapter
    kit = AgentKit(manifest="...", plugin=...).start()  # base=... 不再需要
"""
from setuptools import setup, find_packages
from setuptools.command.build_py import build_py
from pathlib import Path
import platform
import shutil
import subprocess
import sys

HERE = Path(__file__).parent
CORE_DIR = HERE.parent / "core"
BIN_NAME = "agent-kit.exe" if platform.system() == "Windows" else "agent-kit"


class BuildWithBase(build_py):
    """编译 Rust 基座并放入 Python 包内。"""

    def run(self):
        # 先编译 Rust（如果可用）
        binary = CORE_DIR / "target" / "release" / BIN_NAME
        if not binary.exists():
            print(">>> Compiling Rust base (this may take a few minutes)...")
            try:
                subprocess.run(
                    ["cargo", "build", "--release"],
                    cwd=CORE_DIR,
                    check=True,
                )
            except (subprocess.CalledProcessError, FileNotFoundError):
                print("WARNING: Could not compile Rust base.")
                print("The wheel will be created without an embedded binary.")
                print("Users will need to set AGENT_KIT_BASE env var.")
                super().run()
                return

        # 放入 agentkit/bin/
        bin_dir = HERE / "agentkit" / "bin"
        bin_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(binary, bin_dir / BIN_NAME)
        (bin_dir / BIN_NAME).chmod(0o755)

        # 写入版本标记
        (bin_dir / "platform.txt").write_text(
            f"{platform.system()}-{platform.machine()}\n"
        )

        print(f">>> Embedded {BIN_NAME} for {platform.system()}-{platform.machine()}")
        super().run()


setup(
    name="agent-kit",
    version="0.1.0",
    license="Apache-2.0",
    license_files=["../LICENSE", "../NOTICE"],
    description="Agent Kit: Rust engine + Python SDK for building AI agents",
    long_description=open(HERE / "README_PIP.md").read() if (HERE / "README_PIP.md").exists() else "",
    long_description_content_type="text/markdown",
    packages=find_packages(),
    package_data={
        "agentkit": ["bin/*"],
    },
    cmdclass={"build_py": BuildWithBase},
    python_requires=">=3.8",
    classifiers=[
        "Development Status :: 3 - Alpha",
        "Intended Audience :: Developers",
        "License :: OSI Approved :: Apache Software License",
        "Programming Language :: Python :: 3",
        "Programming Language :: Rust",
        "Topic :: Scientific/Engineering :: Artificial Intelligence",
    ],
)
