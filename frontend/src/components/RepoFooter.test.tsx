import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { RepoFooter } from "./RepoFooter";

describe("RepoFooter", () => {
  it("展示 Documents 文档站与 GitHub、AtomGit 开源仓库链接", () => {
    render(<RepoFooter />);
    const documents = screen.getByRole("link", { name: "Documents" });
    const github = screen.getByRole("link", { name: "GitHub" });
    const atomgit = screen.getByRole("link", { name: "AtomGit" });

    expect(documents.getAttribute("href")).toBe("https://acmecast.gcli.cn/");
    expect(github.getAttribute("href")).toBe("https://github.com/jetsung/acmecast");
    expect(atomgit.getAttribute("href")).toBe("https://atomgit.com/jetsung/acmecast");
    expect(documents.getAttribute("target")).toBe("_blank");
    expect(documents.getAttribute("rel")).toBe("noopener noreferrer");
  });
});
