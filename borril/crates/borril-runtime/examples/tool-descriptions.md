# Rust example tool descriptions

## get_weather

Fetch current weather conditions for a city.

## get_weather.city

City name, e.g. "Paris" or "Tokyo".

## get_weather.unit

Optional temperature unit ("celsius" or "fahrenheit").

## inspect_metrics

Read p99 latency and 5xx error rates for a production service.

## inspect_metrics.service

Service name to inspect, e.g. "checkout-api".

## rollback_deployment

Roll back a production service to a previous known-good release.

## rollback_deployment.service

Target service to roll back.

## rollback_deployment.target_release

Release tag to restore.

## rollback_deployment.reason

Concise incident rationale for the audit log.
