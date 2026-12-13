import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { CwdBreadcrumb } from "./CwdBreadcrumb";

const common = {
  home: "C:/Users/test",
  onCd: () => {},
  workspaceRoot: "C:/workspace",
};

describe("shared breadcrumb navigation layout", () => {
  it("preserves the original no-directory fallback", () => {
    const markup = renderToStaticMarkup(
      <CwdBreadcrumb {...common} cwd={null} />,
    );
    expect(markup).toContain("no directory");
    expect(markup).not.toContain("aria-label=\"breadcrumb\"");
  });

  it("renders file mode with navigable parents and a read-only filename", () => {
    const markup = renderToStaticMarkup(
      <CwdBreadcrumb
        {...common}
        cwd={"C:/unrelated"}
        filePath="C:/workspace/docs/report.md"
      />,
    );
    expect(markup).toContain("workspace");
    expect(markup).toContain("docs");
    expect(markup).toContain("report.md");
    expect(markup).not.toContain("unrelated");
    expect(markup).toContain("max-md:hidden");
  });

  it("keeps directory mode's final segment interactive", () => {
    const markup = renderToStaticMarkup(
      <CwdBreadcrumb {...common} cwd="C:/workspace/docs" />,
    );
    expect(markup).toContain("workspace");
    expect(markup).toContain("docs");
    expect(markup).not.toContain("no directory");
    expect(markup).toContain("max-md:hidden");
  });
});
