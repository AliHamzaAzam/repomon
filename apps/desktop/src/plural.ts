/// "1 lane", "2 lanes", "0 lanes". The count is always shown; pass the plural form only for
/// words that do not just take an "s" (`plural(n, "repository", "repositories")`).
export function plural(count: number, singular: string, pluralForm?: string): string {
  return `${count} ${count === 1 ? singular : (pluralForm ?? `${singular}s`)}`;
}
