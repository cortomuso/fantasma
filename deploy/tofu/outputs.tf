output "ssh" {
  value = "root@${upcloud_server.fantasma.network_interface[0].ip_address}"
}

output "private_address" {
  value = upcloud_server.fantasma.network_interface[1].ip_address
}

output "balancer" {
  value = one([for network in upcloud_loadbalancer.public.networks : network.dns_name if network.type == "public"])
}

output "database_url" {
  sensitive = true
  value     = replace(upcloud_managed_database_postgresql.fantasma.service_uri, "sslmode=require", "sslmode=verify-full&sslrootcert=/etc/fantasma/database-ca.pem")
}
