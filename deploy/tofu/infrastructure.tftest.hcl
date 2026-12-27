mock_provider "upcloud" {
  mock_resource "upcloud_server" {
    defaults = {
      network_interface = { ip_address = "10.0.1.15" }
    }
  }

  mock_resource "upcloud_managed_database_postgresql" {
    defaults = {
      service_uri = "postgres://upadmin:secret@fantasma.db.upclouddatabases.com:11569/defaultdb?sslmode=require"
    }
  }

  mock_resource "upcloud_loadbalancer" {
    defaults = {
      networks = { dns_name = "lb-1.upcloudlb.com" }
    }
  }
}

variables {
  env         = "staging"
  hostname    = "app.example.com"
  ssh_key     = "ssh-ed25519 AAAA test"
  bucket      = "test"
  passphrase  = "only for the tests"
  certificate = false
}

run "prod" {
  command = plan

  variables {
    env = "prod"
  }

  assert {
    condition     = upcloud_managed_database_postgresql.fantasma.termination_protection
    error_message = "The database of prod cannot be deleted."
  }

  assert {
    condition     = one(upcloud_network.private.ip_network).address == "10.0.1.0/24"
    error_message = "Prod does not share the network range of staging."
  }
}

run "first_run" {
  assert {
    condition = alltrue([
      for rule in upcloud_firewall_rules.public.firewall_rule :
      (rule.protocol == "tcp" && rule.destination_port_start == "22" && rule.destination_port_end == "22")
      || (rule.protocol == "udp" && contains(["53", "123"], rule.source_port_start) && rule.source_port_start == rule.source_port_end)
      if rule.action != "drop"
    ])
    error_message = "Only SSH and the replies from DNS and time servers enter."
  }

  assert {
    condition = (
      upcloud_server.fantasma.firewall
      && reverse(upcloud_firewall_rules.public.firewall_rule)[0].action == "drop"
      && !contains(["tcp", "udp", "icmp"], reverse(upcloud_firewall_rules.public.firewall_rule)[0].protocol)
    )
    error_message = "The public firewall refuses everything else."
  }

  assert {
    condition = (
      upcloud_server.fantasma.firewall_private
      && upcloud_server.fantasma.firewall_private_default_incoming_action == "drop"
      && [for rule in upcloud_firewall_ruleset.private.rules : "${rule.source_address_start}-${rule.source_address_end} ${rule.destination_port_start}-${rule.destination_port_end}"] == ["10.0.2.0-10.0.2.255 8080-8081"]
    )
    error_message = "The private network reaches only the two copies."
  }

  assert {
    condition     = !upcloud_managed_database_postgresql.fantasma.properties[0].public_access && alltrue([for network in upcloud_managed_database_postgresql.fantasma.network : network.type == "private"])
    error_message = "The database has no public address."
  }

  assert {
    condition     = !upcloud_managed_database_postgresql.fantasma.termination_protection
    error_message = "Staging can be deleted."
  }

  assert {
    condition = (
      upcloud_loadbalancer_backend.fantasma.properties[0].health_check_type == "http"
      && upcloud_loadbalancer_backend.fantasma.properties[0].health_check_url == "/readyz"
      && upcloud_loadbalancer_backend.fantasma.properties[0].health_check_expected_status == 204
      && upcloud_loadbalancer_backend.fantasma.properties[0].health_check_interval == 5
      && upcloud_loadbalancer_backend.fantasma.properties[0].health_check_fall == 2
      && upcloud_loadbalancer_backend.fantasma.properties[0].health_check_rise == 2
      && upcloud_loadbalancer_backend.fantasma.properties[0].timeout_server == 15
    )
    error_message = "The health check has the times that the deploy counts on."
  }

  assert {
    condition     = length(upcloud_loadbalancer_frontend.https) == 0 && length(upcloud_loadbalancer_dynamic_certificate_bundle.public) == 0
    error_message = "Without the CNAME nothing is served and no certificate is asked for."
  }

  assert {
    condition     = output.database_url == "postgres://upadmin:secret@fantasma.db.upclouddatabases.com:11569/defaultdb?sslmode=verify-full&sslrootcert=/etc/fantasma/database-ca.pem"
    error_message = "Fantasma checks the certificate of the database."
  }

  assert {
    condition     = output.balancer == "lb-1.upcloudlb.com"
    error_message = "The CNAME points to the public name of the load balancer."
  }
}

run "second_run" {
  variables {
    certificate = true
  }

  assert {
    condition     = upcloud_loadbalancer_dynamic_certificate_bundle.public[0].hostnames == tolist(["app.example.com"]) && upcloud_loadbalancer_frontend.https[0].port == 443
    error_message = "The load balancer serves the public name on 443."
  }

  assert {
    condition     = upcloud_loadbalancer_frontend_rule.forwarded[0].actions[0].set_forwarded_headers[0].active
    error_message = "Fantasma sees the caller's address."
  }
}
