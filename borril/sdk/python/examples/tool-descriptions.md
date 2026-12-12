# Example tool descriptions

## 01_hello_agent.get_weather

Get current weather conditions for a city.

Args:
    city: City name to look up.
    unit: Preferred temperature scale.

## 02_research_desk.lookup_advisories

Look up known security advisories for a package.

Args:
    package: Package name in lowercase.
    min_severity: Minimum severity threshold to return.

## 02_research_desk.file_ticket

Open an engineering triage ticket.

Args:
    title: Concise summary of the issue.
    owner: Optional team handle (e.g. "sec-eng").
