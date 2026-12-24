import { expect, test } from "@playwright/test";
import { downloads, release } from "../src/data/downloads";
import { operator } from "../src/data/legal";

test("both platforms can be downloaded from the hero and the section", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page.getByText(/coming soon/i)).toHaveCount(0);
  for (const d of downloads) {
    await expect(
      page.locator("#top").getByRole("link", { name: d.action }),
    ).toHaveAttribute("href", d.url);
    const card = page.locator(`#download [data-download="${d.id}"]`);
    await expect(card.getByRole("link", { name: d.action })).toHaveAttribute(
      "href",
      d.url,
    );
    await expect(card.getByRole("link", { name: /SHA-256/ })).toHaveAttribute(
      "href",
      d.checksumUrl,
    );
    for (const text of d.requirements)
      await expect(card.getByText(text)).toBeVisible();
    expect(d.url).toContain(`/v${release.version}/`);
  }
});

test("legal pages exist exactly when the operator is known", async ({
  page,
  request,
}) => {
  await page.goto("/");
  for (const [path, name] of [
    ["impressum", "Impressum"],
    ["datenschutz", "Datenschutz"],
  ]) {
    const link = page.getByRole("contentinfo").getByRole("link", { name });
    await expect(link).toHaveCount(operator ? 1 : 0);
    expect((await request.get(`/${path}`)).ok()).toBe(operator !== null);
  }
});
